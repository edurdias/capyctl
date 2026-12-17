//! ADR 0046 P4 / T61: admin grant commands and explicitly addressed desktop reads.
use crate::{
    grammar::{Command, DesktopScope},
    output::{OutputFormat, StructuredError},
};
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::{io::IsTerminal, path::Path, time::Duration};

mod credential;

fn error(code: &'static str, message: &str) -> StructuredError {
    StructuredError {
        code,
        message: message.into(),
        retry_after_ms: None,
    }
}

/// A refusal of a request that presented a desktop grant: the shared fixed
/// words, with the grant-specific `unauthenticated` wording, never raw text.
fn public_error(code: &str) -> StructuredError {
    if code == "management_unavailable" {
        return error(
            "management_unavailable",
            "Keystone could not be reached. Check that the selected role is running, then retry.",
        );
    }
    let (code, reason, action) = keystone_management::desktop::public_grant_refusal(code)
        .or_else(|| keystone_management::desktop::public_grant_refusal("internal"))
        .expect("internal has fixed desktop vocabulary");
    StructuredError {
        code,
        message: format!("{reason} {action}"),
        retry_after_ms: None,
    }
}

/// `queue_full` and `desktop_action_limit` are the refusals whose
/// `Retry-After` is meaningful to a client; the delay saturates.
fn with_retry_after(mut failure: StructuredError, delay: Option<Duration>) -> StructuredError {
    if matches!(failure.code, "queue_full" | "desktop_action_limit") {
        failure.retry_after_ms =
            delay.map(|delay| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX));
    }
    failure
}
pub fn supports(command: &Command) -> bool {
    matches!(
        command,
        Command::DesktopAuthorize { .. }
            | Command::DesktopGrants
            | Command::DesktopRevoke { .. }
            | Command::DesktopRead { .. }
    )
}
fn client() -> Result<Client, StructuredError> {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| error("internal", "Could not create the desktop management client"))
}
async fn request(
    client: &Client,
    endpoint: &str,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, StructuredError> {
    let mut request = client
        .request(method, format!("{endpoint}{path}"))
        .bearer_auth(token);
    if path.ends_with("/actions") {
        request = request.header("idempotency-key", ulid::Ulid::new().to_string());
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let mut response = request.send().await.map_err(|_| {
        error(
            "management_unavailable",
            "Desktop management request did not complete",
        )
    })?;
    let status = response.status();
    let retry_after = crate::desktop_watch::retry_after_header(response.headers());
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| {
        error(
            "management_unavailable",
            "Desktop management response was interrupted",
        )
    })? {
        if bytes.len().saturating_add(chunk.len()) > 16 * 1024 * 1024 {
            return Err(error(
                "internal",
                "Desktop management response exceeds its bound",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| error("internal", "Invalid desktop management response"))?;
    if !status.is_success() {
        // Administrative grant management retains its established CLI classes.
        if path.starts_with("/desktop/grants") {
            return Err(crate::client::refusal(status, &value));
        }
        let code = value["error"]["code"].as_str().unwrap_or_else(|| {
            if status == reqwest::StatusCode::UNAUTHORIZED {
                "unauthenticated"
            } else {
                "internal"
            }
        });
        return Err(with_retry_after(public_error(code), retry_after));
    }
    Ok(value)
}

/// `None` means the watch broker already wrote its complete records. Raw
/// credential state is deliberately neither Debug nor Serialize.
pub async fn execute(
    command: &Command,
    state_dir: &Path,
    config: Option<&Path>,
    format: OutputFormat,
) -> Result<Option<Value>, StructuredError> {
    if let Command::DesktopRead {
        address,
        source,
        watch,
        after,
    } = command
    {
        if !address.ip().is_loopback() || address.port() == 0 {
            return Err(error(
                "invalid_request",
                "Desktop grants require an explicit loopback address and non-zero port",
            ));
        }
        let token = credential::read(source)?;
        let endpoint = format!("http://{address}/management/v1");
        if *watch {
            crate::desktop_watch::run_authenticated(
                endpoint,
                token,
                true,
                after.as_deref(),
                format,
            )
            .await?;
            return Ok(None);
        }
        let value = request(
            &client()?,
            &endpoint,
            &token,
            Method::GET,
            "/desktop/status",
            None,
        )
        .await?;
        if !crate::desktop_watch::compatible(&value, false) {
            return Err(error(
                "unsupported_capability",
                "Upgrade needed: this role does not provide compatible cached desktop status",
            ));
        }
        return Ok(Some(value));
    }
    let (endpoint, token, _) = crate::client::management_context(state_dir, config)?;
    let client = client()?;
    let result = match command {
        Command::DesktopAuthorize {
            name,
            scope,
            token_file,
            print_token,
        } => {
            // ADR 0046 L3: the token goes to a private file, or to a terminal. A
            // pipe or file on stdout may land in logs, so it needs --print-token.
            // Refused before anything is minted.
            if token_file.is_none() && !*print_token && !std::io::stdout().is_terminal() {
                return Err(error(
                    "invalid_request",
                    "Stdout is not a terminal, so the token would go to a pipe or file that may be logged. Use --token-file PATH, or --print-token to print it there on purpose",
                ));
            }
            // Reserve exclusively before minting: an unsafe/existing destination
            // cannot create an undisclosed live grant as a side effect.
            let destination = token_file
                .as_deref()
                .map(credential::Destination::create)
                .transpose()?;
            // ADR 0046 / ADR 0050: neither destructive permission is implicit.
            if *scope == DesktopScope::Manage {
                eprintln!("warning: this manage grant can delete deployments and create or revoke inference keys");
            }
            let mut body = json!({"scope": match scope { DesktopScope::Read => "read", DesktopScope::Operate => "operate", DesktopScope::Manage => "manage" }});
            if let Some(name) = name {
                body["name"] = json!(name);
            }
            let mut value = request(
                &client,
                &endpoint,
                &token,
                Method::POST,
                "/desktop/grants",
                Some(body),
            )
            .await?;
            let grant_id = value["grant"]["id"].as_str().map(str::to_owned);
            let undelivered = |failure: StructuredError| {
                let (client, endpoint, token) = (client.clone(), endpoint.clone(), token.clone());
                async move {
                    // A live grant nobody holds is cleaned up, best effort.
                    if let Some(id) = grant_id {
                        let _ = request(
                            &client,
                            &endpoint,
                            &token,
                            Method::POST,
                            &format!("/desktop/grants/{id}/revoke"),
                            None,
                        )
                        .await;
                    }
                    failure
                }
            };
            let Some(issued) = value
                .as_object_mut()
                .and_then(|object| object.remove("token"))
            else {
                return Err(undelivered(error(
                    "internal",
                    "Desktop authorization returned no token",
                ))
                .await);
            };
            let Some(issued) = issued.as_str().filter(|token| credential::valid(token)) else {
                return Err(undelivered(error(
                    "internal",
                    "Desktop authorization returned an invalid token",
                ))
                .await);
            };
            if let Some(destination) = destination {
                if let Err(failure) = destination.deliver(issued) {
                    return Err(undelivered(failure).await);
                }
            } else {
                eprintln!(
                    "warning: the token below is shown once and cannot be read back; store it in a private file, and revoke the grant if it was logged"
                );
                value["token"] = json!(issued);
            }
            value
        }
        Command::DesktopGrants => {
            request(
                &client,
                &endpoint,
                &token,
                Method::GET,
                "/desktop/grants",
                None,
            )
            .await?
        }
        Command::DesktopRevoke { name_or_id } => {
            let path = if let Some(name_or_id) = name_or_id {
                // A label is one URL segment, even when it contains punctuation.
                let mut url = reqwest::Url::parse(&endpoint)
                    .map_err(|_| error("internal", "Invalid management endpoint"))?;
                let prefix_len = url.path().trim_end_matches('/').len();
                url.path_segments_mut()
                    .map_err(|_| error("internal", "Invalid management endpoint"))?
                    .pop_if_empty()
                    .push("desktop")
                    .push("grants")
                    .push(name_or_id)
                    .push("revoke");
                url.path()[prefix_len..].to_owned()
            } else {
                "/desktop/grants/revoke-all".into()
            };
            request(&client, &endpoint, &token, Method::POST, &path, None).await?
        }
        _ => return Err(error("unsupported", "Not a desktop grant command")),
    };
    Ok(Some(result))
}

/// ADR 0021: metadata lists are tables; mutations have summary/details. The
/// token has one row only, and is absent when a token file was requested.
pub fn text(command: &Command, value: &Value) -> String {
    if matches!(command, Command::DesktopGrants) {
        let rows: Vec<_> = value["grants"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|grant| {
                ["id", "name", "scope", "created_at_ms", "last_used_at_ms"]
                    .iter()
                    .map(|key| crate::table::text(&grant[*key]))
                    .collect()
            })
            .collect();
        return crate::table::table(
            &["ID", "NAME", "SCOPE", "CREATED (MS)", "LAST USED (MS)"],
            &rows,
        );
    }
    if matches!(command, Command::DesktopAuthorize { .. }) {
        let grant = &value["grant"];
        let mut detail = crate::detail::Detail::new("Desktop grant authorized")
            .row("ID", crate::table::text(&grant["id"]))
            .row("Name", crate::table::text(&grant["name"]))
            .row("Scope", crate::table::text(&grant["scope"]))
            .row("Created (ms)", crate::table::text(&grant["created_at_ms"]))
            .row(
                "Last used (ms)",
                crate::table::text(&grant["last_used_at_ms"]),
            );
        if let Some(token) = value["token"].as_str() {
            detail = detail.row("Token", token);
        }
        return detail.render();
    }
    crate::detail::Detail::new("Desktop grant revocation complete")
        .row("Revoked", crate::table::text(&value["revoked"]))
        .render()
}

/// ADR 0046 / T61: lifecycle transport never opens role state or journals.
pub async fn execute_action(
    invocation: &crate::grammar::Invocation,
) -> Result<Value, StructuredError> {
    use crate::grammar::{Command, LifecycleAction};
    fn error(code: &'static str, _message: &str) -> StructuredError {
        public_error(code)
    }
    let (address, source) = invocation
        .desktop_action
        .as_ref()
        .ok_or_else(|| error("invalid_request", "Missing desktop credential"))?;
    if !address.ip().is_loopback() || address.port() == 0 {
        return Err(error(
            "invalid_request",
            "Desktop grants require a loopback address",
        ));
    }
    if invocation.evict
        || invocation.wait
        || invocation.initialize_timeout_ms.is_some()
        || invocation.request_id.is_some()
    {
        return Err(error(
            "unsupported_capability",
            "Desktop grants do not support action overrides",
        ));
    }
    let (id, action, stop_first) = match &invocation.command {
        Command::Lifecycle { deployment, action } => (
            deployment,
            match action {
                LifecycleAction::Start => "start",
                LifecycleAction::Park => "park",
                LifecycleAction::Stop => "stop",
                _ => {
                    return Err(error(
                        "unsupported_capability",
                        "Desktop action is not supported",
                    ))
                }
            },
            false,
        ),
        Command::Delete { deployment, stop } => (deployment, "delete", *stop),
        _ => {
            return Err(error(
                "unsupported_capability",
                "Desktop action is not supported",
            ))
        }
    };
    let token = credential::read(source)?;
    let endpoint = format!("http://{address}/management/v1");
    let client = client()?;
    let mut status = request(
        &client,
        &endpoint,
        &token,
        Method::GET,
        "/desktop/status",
        None,
    )
    .await?;
    if !crate::desktop_watch::compatible(&status, false) {
        return Err(error(
            "unsupported_capability",
            "Upgrade needed: incompatible desktop status",
        ));
    }
    // Scope preflight precedes even the stop half of delete --stop.
    if !status["capabilities"]["actions"]
        .as_array()
        .is_some_and(|actions| actions.iter().any(|a| a == action))
    {
        return Err(error(
            "desktop_scope_refused",
            "Desktop grant does not permit this action",
        ));
    }
    fn deployment<'a>(status: &'a Value, id: &str) -> Result<&'a Value, StructuredError> {
        status["deployments"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == id))
            .ok_or_else(|| error("not_found", "Deployment ID is absent from desktop status"))
    }
    fn revision(row: &Value) -> Result<i64, StructuredError> {
        row["revision"]
            .as_str()
            .and_then(|v| v.parse().ok())
            .ok_or_else(|| error("unsupported_capability", "Desktop revision is incompatible"))
    }
    let mut current_revision = revision(deployment(&status, id)?)?;
    let path = format!("/deployments/{id}/actions");
    if action == "delete" && stop_first {
        if let Err(failure) = request(
            &client,
            &endpoint,
            &token,
            Method::POST,
            &path,
            Some(json!({"action":"stop","expected_revision":current_revision})),
        )
        .await
        {
            if failure.code == "management_unavailable" {
                return Ok(json!({"deleted":false,"cleanup":"pending"}));
            }
            return Err(failure);
        }
        // ADR 0046: fixed client bound, not a server cleanup-policy override.
        let until = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let snapshot = tokio::time::timeout_at(
                until,
                request(
                    &client,
                    &endpoint,
                    &token,
                    Method::GET,
                    "/desktop/status",
                    None,
                ),
            )
            .await;
            match snapshot {
                Ok(Ok(value)) => status = value,
                Ok(Err(failure)) if failure.code != "management_unavailable" => {
                    return Err(failure)
                }
                _ => return Ok(json!({"deleted":false,"cleanup":"pending"})),
            }
            if !crate::desktop_watch::compatible(&status, false) {
                return Err(error(
                    "unsupported_capability",
                    "Upgrade needed: incompatible desktop status",
                ));
            }
            let Ok(row) = deployment(&status, id) else {
                return Ok(json!({"deleted":false,"cleanup":"pending"}));
            };
            let online = row["hosts"].as_array().is_some_and(|hosts| {
                hosts.iter().all(|id| {
                    status["hosts"].as_array().is_some_and(|rows| {
                        rows.iter()
                            .any(|host| host["id"] == *id && host["connectivity"] == "online")
                    })
                })
            });
            if !online {
                return Ok(json!({"deleted":false,"cleanup":"pending"}));
            }
            let instances_stopped = row["instances"].as_array().is_some_and(|instances| {
                instances.iter().all(|instance| {
                    instance["state"] == "stopped"
                        && instance.get("operation") == Some(&Value::Null)
                })
            });
            if row["state"] == "stopped"
                && row.get("operation") == Some(&Value::Null)
                && instances_stopped
            {
                current_revision = revision(row)?;
                break;
            }
            if tokio::time::Instant::now() + Duration::from_millis(250) >= until {
                return Ok(json!({"deleted":false,"cleanup":"pending"}));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
    let mut result = request(
        &client,
        &endpoint,
        &token,
        Method::POST,
        &path,
        Some(json!({"action":action,"expected_revision":current_revision})),
    )
    .await?;
    if action == "delete" {
        result["deleted"] = json!(true);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    // T61 / ADR 0046: preserve closed codes and fixed text, never raw diagnostics.
    #[test]
    fn desktop_refusals_use_the_shared_vocabulary() {
        for code in [
            "revision_conflict",
            "checkpoint_unusable",
            "host_policy_denied",
            "desktop_scope_refused",
            "desktop_grant_limit",
            "capability_missing",
        ] {
            let failure = super::public_error(code);
            let (canonical, reason, action) =
                keystone_management::desktop::public_refusal(code).unwrap();
            assert_eq!(failure.code, canonical);
            assert_eq!(failure.message, format!("{reason} {action}"));
        }
        assert_eq!(
            super::public_error("untrusted diagnostic /private/path").code,
            "internal"
        );
    }

    // T61 / ADR 0046: every closed code a grant request can be refused with
    // keeps its own wire code; none degrades to `internal` once the shared
    // vocabulary knows it.
    #[test]
    fn grant_refusal_codes_are_never_degraded_to_internal() {
        for code in [
            "unauthenticated",
            "origin_refused",
            "desktop_scope_refused",
            "desktop_grant_limit",
            "desktop_action_limit",
            "queue_full",
            "not_found",
            "method_not_allowed",
            "unsupported_media_type",
            "body_too_large",
            "invalid_request",
            "deadline_exceeded",
            "revision_conflict",
            "idempotency_conflict",
            "lifecycle_conflict",
            "runtime_retained",
            "delete_requires_cleanup",
            "reconciliation_required",
            "capacity_blocked",
            "unsupported_capability",
            "capability_missing",
            "internal",
        ] {
            assert_eq!(super::public_error(code).code, code, "{code}");
        }
    }

    // T61 / ADR 0046: a presented grant is not a browser sign-in; the same
    // closed code carries the grant words, and nothing sends the user to sign
    // a browser in.
    #[test]
    fn grant_unauthenticated_has_grant_words() {
        let failure = super::public_error("unauthenticated");
        let (code, reason, action) =
            keystone_management::desktop::public_grant_refusal("unauthenticated").unwrap();
        assert_eq!(failure.code, code);
        assert_eq!(failure.code, "unauthenticated");
        assert_eq!(failure.message, format!("{reason} {action}"));
        assert!(!failure.message.contains("browser"));
        assert!(!failure.message.contains("open ui"));
        assert_ne!(failure.message, {
            let (_, reason, action) =
                keystone_management::desktop::public_refusal("unauthenticated").unwrap();
            format!("{reason} {action}")
        });
    }

    // ADR 0046: only the two retryable desktop limits carry a delay, and it saturates.
    #[test]
    fn retry_after_is_attached_only_to_the_limits() {
        use std::time::Duration;
        for code in ["queue_full", "desktop_action_limit"] {
            let failure = super::with_retry_after(
                super::public_error(code),
                Some(Duration::from_millis(1500)),
            );
            assert_eq!(failure.retry_after_ms, Some(1500));
            assert_eq!(
                super::with_retry_after(super::public_error(code), None).retry_after_ms,
                None
            );
            assert_eq!(
                super::with_retry_after(
                    super::public_error(code),
                    Some(Duration::from_secs(u64::MAX))
                )
                .retry_after_ms,
                Some(u64::MAX)
            );
        }
        for code in [
            "lifecycle_conflict",
            "unauthenticated",
            "internal",
            "not_found",
        ] {
            assert_eq!(
                super::with_retry_after(super::public_error(code), Some(Duration::from_secs(5)))
                    .retry_after_ms,
                None,
                "{code}"
            );
        }
    }

    // T61 / ADR 0046: journal-free grants must not promise administrative replay.
    #[tokio::test]
    async fn grant_request_identity_is_refused_before_credentials_or_http() {
        for verb in ["start", "park", "stop", "delete"] {
            let invocation = crate::grammar::parse_invocation([
                "keystone",
                verb,
                "deployment",
                "deployment-id",
                "--address",
                "127.0.0.1:1",
                "--token-file",
                "missing-private-token",
                "--request-id",
                "01M5E0M1C4VQT1DXDZNMJ75NRN",
            ])
            .unwrap();
            let failure = super::execute_action(&invocation).await.unwrap_err();
            assert_eq!(failure.code, "unsupported_capability");
        }
    }
}
