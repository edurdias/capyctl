//! Local management client for the generated standalone configuration.
//! SPEC §14 / §16.5: commands use authenticated management, never direct stores.

use crate::client_journal::RequestJournal;
use crate::grammar::{Command, LifecycleAction, ListResource, Resource};
use crate::output::StructuredError;
use keystone_config::engine_env::{is_owned, EnvRefusal};
use reqwest::{Client, Method};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fmt::Write as _, path::Path, time::Duration};

// SPEC §6.3 (W6): `delete deployment --stop`.
mod delete;

/// ADR 0014 amendment A1: the window used only against a server whose status
/// does not report the deployment's timeouts (the previous fixed window).
const LEGACY_WINDOW_MS: i64 = 900_000;
/// How long `--wait` keeps polling after the operation's own deadline.
const WAIT_MARGIN_MS: i64 = 10_000;
/// SPEC §6.4: the first and largest delay between retries of a status read
/// that failed transiently while `--wait` observes an operation.
const FIRST_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);

fn error(code: &'static str, message: impl Into<String>) -> StructuredError {
    StructuredError {
        code,
        message: message.into(),
        retry_after_ms: None,
    }
}

pub fn supports(command: &Command) -> bool {
    matches!(
        command,
        Command::Deploy { .. }
            | Command::Status { .. }
            | Command::DesktopStatus
            | Command::List {
                resource: ListResource::Deployments
            }
            | Command::Inspect {
                resource: Resource::Deployment,
                ..
            }
            | Command::Lifecycle {
                action: LifecycleAction::Start
                    | LifecycleAction::Stop
                    | LifecycleAction::Park
                    | LifecycleAction::Preinitialize,
                ..
            }
            | Command::InstanceLifecycle { .. }
            | Command::Delete { .. }
    )
}

struct Management {
    client: Client,
    token: String,
    endpoint: String,
    journal: Option<RequestJournal>,
    /// ADR 0014 amendment A1: the operator's `--initialize-timeout`.
    initialize_timeout_ms: Option<i64>,
    /// Owner decision 2026-09-23: `start --evict`.
    evict: bool,
    /// SPEC §6.4: `start --wait`.
    wait_start: bool,
}

impl Management {
    fn begin_request(
        &mut self,
        root: &Path,
        request_id: Option<&str>,
        intent: Value,
    ) -> Result<(), StructuredError> {
        let id = request_id
            .map(str::to_owned)
            .unwrap_or_else(|| ulid::Ulid::new().to_string());
        let authorization = Sha256::digest(self.token.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        self.journal = Some(RequestJournal::open(
            root,
            &id,
            &self.endpoint,
            authorization,
            intent,
        )?);
        eprintln!("Request identity: {id} (reuse --request-id {id} to recover this command)");
        Ok(())
    }
    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, StructuredError> {
        let step = if path == "/deployments" {
            "create"
        } else {
            "action"
        };
        let (status, value) = self
            .exchange_bounded(method, path, body.map(|body| (step, body)), None)
            .await?;
        if !status.is_success() {
            return Err(refusal(status, &value));
        }
        Ok(value)
    }

    /// One management exchange. A mutation's exact body is committed to the
    /// request journal under `step` before it is sent (SPEC §13). A refusal is
    /// returned with its status and body, for callers that act on its code.
    async fn exchange(
        &self,
        method: Method,
        path: &str,
        body: Option<(&str, Value)>,
    ) -> Result<(reqwest::StatusCode, Value), StructuredError> {
        self.exchange_bounded(method, path, body, None).await
    }

    /// As [`Self::exchange`], with a longer bound on this one request (an
    /// evicting start waits for its victims to drain and be released).
    async fn exchange_bounded(
        &self,
        method: Method,
        path: &str,
        body: Option<(&str, Value)>,
        timeout: Option<Duration>,
    ) -> Result<(reqwest::StatusCode, Value), StructuredError> {
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.endpoint))
            .bearer_auth(&self.token);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        if let Some((step, body)) = body {
            // SPEC §13: commit exact body/deadline/fence before the first send.
            let mutation = self
                .journal
                .as_ref()
                .ok_or_else(|| error("internal", "Mutation has no request identity"))?
                .prepare(step, path, body)?;
            request = request
                .header("idempotency-key", mutation.key)
                .json(&mutation.body);
        }
        let mut response = request.send().await.map_err(|_| {
            error(
                "management_unavailable",
                "Management request did not complete; inspect status before retrying",
            )
        })?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            error(
                "management_unavailable",
                "Management response was interrupted",
            )
        })? {
            if bytes.len().saturating_add(chunk.len()) > 8 * 1024 * 1024 {
                return Err(error("internal", "Management response exceeds its bound"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| error("internal", "Invalid management response"))?;
        Ok((status, value))
    }

    async fn snapshot(&self) -> Result<Value, StructuredError> {
        self.request(Method::GET, "/snapshot", None).await
    }

    async fn action(&self, id: &str, action: &str) -> Result<(Value, i64), StructuredError> {
        self.action_on(id, action, None).await
    }

    /// Owner decision Q7: `instance` addresses one instance of the deployment.
    /// Returns the receipt and the deadline the command carried.
    async fn action_on(
        &self,
        id: &str,
        action: &str,
        instance: Option<u32>,
    ) -> Result<(Value, i64), StructuredError> {
        if let Some(saved) = self
            .journal
            .as_ref()
            .ok_or_else(|| error("internal", "Mutation has no request identity"))?
            .saved("action")?
        {
            // SPEC §13: a recovered command replays its exact body, deadline
            // and `--evict` included.
            let deadline = saved.body["deadline_ms"].as_i64().unwrap_or(0);
            let evicting = saved.body["evict"].as_bool().unwrap_or(false);
            let receipt = self
                .send_action(
                    &saved.path,
                    saved.body,
                    evicting.then(|| evict_bound(deadline)),
                )
                .await?;
            return Ok((receipt, deadline));
        }
        let snapshot = self.snapshot().await?;
        let deployment = deployment(&snapshot, id)?;
        let id = deployment["id"]
            .as_str()
            .ok_or_else(|| error("internal", "Missing deployment identity"))?;
        let revision: i64 = deployment["revision"]
            .as_str()
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| error("internal", "Invalid deployment revision"))?;
        let window = window(deployment, action, self.initialize_timeout_ms)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| error("internal", "System clock unavailable"))?
            .as_millis();
        let deadline = i64::try_from(now)
            .ok()
            .and_then(|now| now.checked_add(window))
            .ok_or_else(|| error("internal", "System clock unavailable"))?;
        let path = match instance {
            None => format!("/deployments/{id}/actions"),
            Some(index) => format!("/deployments/{id}/instances/{index}/actions"),
        };
        let mut body =
            json!({"action": action, "expected_revision": revision, "deadline_ms": deadline});
        // Owner decision 2026-09-23: only a start evicts, and only when asked.
        let evicting = self.evict && action == "start";
        if evicting {
            body["evict"] = json!(true);
        }
        let receipt = self
            .send_action(&path, body, evicting.then(|| evict_bound(deadline)))
            .await?;
        Ok((receipt, deadline))
    }

    /// Send one action body, journaled before it is sent (SPEC §13).
    async fn send_action(
        &self,
        path: &str,
        body: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, StructuredError> {
        // SPEC T54 / ADR 0019: a declared request can still be waiting for
        // the host's size walk. Only a waiting start retries that refusal,
        // with the exact journaled body and its original Initialize deadline.
        let wait_for_size = self.wait_start && body["action"] == "start";
        let deadline_ms = body["deadline_ms"].as_i64().unwrap_or(0);
        let mut body = body;
        let mut announced = false;
        let mut backoff = FIRST_BACKOFF;
        loop {
            let (status, value) = self
                .exchange_bounded(Method::POST, path, Some(("action", body)), timeout)
                .await?;
            if status.is_success() {
                return Ok(value);
            }
            if !wait_for_size
                || value["error"]["code"] != "checkpoint_digest_pending"
                || value["error"]["retryable"] != true
            {
                return Err(refusal(status, &value));
            }
            let remaining_ms = deadline_ms.saturating_sub(keystone_protocol::now_unix_ms());
            if remaining_ms <= 0 {
                return Err(refusal(status, &value));
            }
            if !announced {
                eprintln!(
                    "Waiting for the checkpoint weights to be sized (within the start deadline)"
                );
                announced = true;
            }
            tokio::time::sleep(backoff.min(Duration::from_millis(remaining_ms as u64))).await;
            if keystone_protocol::now_unix_ms() >= deadline_ms {
                return Err(refusal(status, &value));
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
            body = self
                .journal
                .as_ref()
                .ok_or_else(|| error("internal", "Mutation has no request identity"))?
                .saved("action")?
                .ok_or_else(|| error("internal", "Missing saved start"))?
                .body;
        }
    }

    /// Owner decision 2026-09-25: `start deployment --wait` waits for every
    /// instance the start targets, not only the one whose operation the
    /// receipt names. It succeeds only once each active instance has been
    /// Ready; an instance that ends without becoming Ready (not placed before
    /// the start's deadline, a failed launch) fails the wait, and so does the
    /// deadline passing with an instance still queued. Never a success on a
    /// partial start.
    async fn wait_all(&self, receipt: Value, deadline_ms: i64) -> Result<Value, StructuredError> {
        let first = self.wait(receipt.clone(), deadline_ms).await?;
        let id = receipt["deployment_id"].as_str().unwrap_or("").to_owned();
        let mut seen = std::collections::BTreeSet::new();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|now| i64::try_from(now.as_millis()).ok())
            .unwrap_or(0);
        let remaining = if deadline_ms > 0 {
            deadline_ms
                .saturating_sub(now_ms)
                .saturating_add(WAIT_MARGIN_MS)
                .max(WAIT_MARGIN_MS)
        } else {
            LEGACY_WINDOW_MS + WAIT_MARGIN_MS
        };
        let until = tokio::time::Instant::now()
            + Duration::from_millis(u64::try_from(remaining).unwrap_or(0));
        let mut view = first["deployment"].clone();
        loop {
            match replicas(&view, &mut seen) {
                Replicas::AllReady => {
                    return Ok(json!({"receipt": first["receipt"], "deployment": view}))
                }
                Replicas::Failed(failure) => return Err(failure),
                Replicas::Pending => {}
            }
            if tokio::time::Instant::now() >= until {
                let queued: Vec<String> = view["instances"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|i| {
                        !seen.contains(&i["index"].as_u64().unwrap_or(0))
                            && i["lifecycle"] != "retiring"
                    })
                    .map(|i| {
                        format!(
                            "instance {} {}{}",
                            i["index"],
                            i["observed_state"].as_str().unwrap_or("unknown"),
                            i["last_error"]
                                .as_str()
                                .map(|e| format!(" ({e})"))
                                .unwrap_or_default()
                        )
                    })
                    .collect();
                let placement = view["instances"].as_array().into_iter().flatten().any(|i| {
                    i["last_error"]
                        .as_str()
                        .is_some_and(|e| e.starts_with("placement:"))
                });
                return Err(error(
                    if placement { "insufficient_resources" } else { "activation_timeout" },
                    format!(
                        "Wait expired before every instance was ready: {}; the start is partial and was not cancelled",
                        queued.join(", ")
                    ),
                ));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            // SPEC §6.4: a transient status failure is retried within the bound.
            match self.exchange(Method::GET, "/snapshot", None).await {
                Ok((status, snapshot)) if status.is_success() => {
                    view = deployment(&snapshot, &id)?.clone();
                }
                Ok((status, value))
                    if matches!(status.as_u16(), 429 | 502 | 503 | 504)
                        || value["error"]["retryable"] == true => {}
                Err(failure) if failure.code == "management_unavailable" => {}
                Ok((status, value)) => return Err(refusal(status, &value)),
                Err(failure) => return Err(failure),
            }
        }
    }

    /// ADR 0014 §7 (WE3): a new checkpoint's digest is measured by a host
    /// after the deploy is accepted, and activation waits for it
    /// (`checkpoint_digest_pending`). `deploy model --activate` and `start
    /// --wait` wait here for that measurement instead of being refused, so one
    /// command starts a new checkpoint (found walking the guides 2026-09-25).
    /// The wait is bounded by the start's own Initialize window (the
    /// conservative pending value, or `--initialize-timeout`); nothing is
    /// started if it expires. A digest that is recorded, mismatched or absent
    /// ends the wait at once, and the start that follows decides. ADR 0008:
    /// a declared remote source that is still downloading is waited for the
    /// same way, within the same bound (owner decision 2026-09-25).
    async fn await_activation_inputs(&self, id: &str) -> Result<(), StructuredError> {
        let mut until: Option<(tokio::time::Instant, i64)> = None;
        let mut backoff = FIRST_BACKOFF;
        loop {
            let snapshot = match self.exchange(Method::GET, "/snapshot", None).await {
                Ok((status, snapshot)) if status.is_success() => snapshot,
                // SPEC §6.4: a transient status failure is retried within the bound.
                Ok((status, value))
                    if until.is_some()
                        && (matches!(status.as_u16(), 429 | 502 | 503 | 504)
                            || value["error"]["retryable"] == true) =>
                {
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Ok((status, value)) => return Err(refusal(status, &value)),
                Err(failure) => return Err(failure),
            };
            backoff = FIRST_BACKOFF;
            let current = deployment(&snapshot, id)?;
            // T68: a retired revision will never materialize on this release.
            // Let start return its authoritative refusal and recovery command.
            if current["conditions"].as_array().is_some_and(|conditions| {
                conditions
                    .iter()
                    .any(|c| c == keystone_config::registration::RETIRED_ENGINE_CODE)
            }) {
                return Ok(());
            }
            let digest = &current["checkpoint_digest"];
            let digest_pending = digest["state"] == "pending" && digest["provisional"] == true;
            if digest_pending {
                if let Some(blocked) = unmeasurable(current, digest) {
                    return Err(blocked);
                }
            }
            // ADR 0008 (owner decision 2026-09-25): a declared remote source is
            // waited for the same way; found live, `--activate --wait` was
            // refused `model_source_pending` while the download ran.
            let source_pending = model_source_pending(current);
            // SPEC §6.4: a start right after a stop waits for the stop to
            // settle (verified cleanup) instead of being refused meanwhile.
            let stop_pending = stopping(current);
            if !digest_pending && !source_pending && !stop_pending {
                return Ok(());
            }
            let (deadline, window_ms) = match until {
                Some(bound) => bound,
                None => {
                    let window_ms = window(current, "start", self.initialize_timeout_ms)?;
                    let name = current["name"].as_str().unwrap_or(id);
                    let what = if stop_pending {
                        format!("the stop of {name} to finish")
                    } else if source_pending {
                        format!("the model source of {name} to be downloaded and verified")
                    } else {
                        format!("the checkpoint digest of {name} to be measured")
                    };
                    eprintln!("Waiting for {what} (at most {}s)", window_ms / 1000);
                    let bound = (
                        tokio::time::Instant::now()
                            + Duration::from_millis(u64::try_from(window_ms).unwrap_or(0)),
                        window_ms,
                    );
                    until = Some(bound);
                    bound
                }
            };
            if tokio::time::Instant::now() >= deadline {
                let name = current["name"].as_str().unwrap_or(id);
                let message = if stop_pending {
                    format!(
                        "still_stopping: {name} was still stopping after {}s; nothing was started. `keystone status deployment {name}` shows it; run `keystone start deployment {name} --wait` again once it is stopped",
                        window_ms / 1000
                    )
                } else if source_pending {
                    format!(
                        "model_source_pending: the model source of {name} was still being downloaded after {}s; nothing was started. `keystone status deployment {name}` shows its progress; run `keystone start deployment {name} --wait` again once it is verified",
                        window_ms / 1000
                    )
                } else {
                    format!(
                        "checkpoint_digest_pending: the checkpoint digest of {name} was still being measured after {}s; nothing was started. `keystone status deployment {name}` shows it; run `keystone start deployment {name} --wait` again once it is recorded",
                        window_ms / 1000
                    )
                };
                return Err(error("activation_timeout", message));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    async fn wait(&self, receipt: Value, deadline_ms: i64) -> Result<Value, StructuredError> {
        let operation = receipt["operation_id"]
            .as_str()
            .ok_or_else(|| error("internal", "Missing accepted operation identity"))?;
        // Poll until the operation's own deadline, plus a margin for its outcome
        // to be recorded; the fixed 910 s only when the deadline is unknown.
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|now| i64::try_from(now.as_millis()).ok())
            .unwrap_or(0);
        let remaining = if deadline_ms > 0 {
            deadline_ms
                .saturating_sub(now_ms)
                .saturating_add(WAIT_MARGIN_MS)
                .max(WAIT_MARGIN_MS)
        } else {
            LEGACY_WINDOW_MS + WAIT_MARGIN_MS
        };
        let deadline = tokio::time::Instant::now()
            + Duration::from_millis(u64::try_from(remaining).unwrap_or(0));
        let mut backoff = FIRST_BACKOFF;
        loop {
            // SPEC §6.4: `--wait` observes the operation; a transient failure
            // of one status read (the request did not complete, or the server
            // was busy or unavailable) is retried with bounded backoff within
            // the wait's bound instead of ending the wait early.
            let snapshot = match self.exchange(Method::GET, "/snapshot", None).await {
                Ok((status, snapshot)) if status.is_success() => {
                    backoff = FIRST_BACKOFF;
                    snapshot
                }
                Ok((status, value))
                    if matches!(status.as_u16(), 429 | 502 | 503 | 504)
                        || value["error"]["retryable"] == true =>
                {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(refusal(status, &value));
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Err(failure) if failure.code == "management_unavailable" => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(failure);
                    }
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Ok((status, value)) => return Err(refusal(status, &value)),
                Err(failure) => return Err(failure),
            };
            let result = snapshot["operations"]
                .as_array()
                .and_then(|ops| ops.iter().find(|op| op["id"] == operation));
            if let Some(result) = result {
                match result["state"].as_str() {
                    Some("succeeded") => {
                        return Ok(
                            json!({"receipt": receipt, "deployment": deployment(&snapshot, receipt["deployment_id"].as_str().unwrap_or(""))?}),
                        )
                    }
                    Some("failed" | "cancelled") => {
                        return Err(error(
                            "operation_failed",
                            failure_message(&snapshot, operation),
                        ))
                    }
                    _ => {}
                }
            }
            // Found live 2026-10-04: a start that gave up (a refused launch,
            // its retries spent) stays pending until its deadline; nothing
            // more is attempted for it, so the wait ends now with its reason.
            if gave_up(&snapshot, operation) {
                let message = failure_message(&snapshot, operation);
                return Err(error(failure_code(&message), message));
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(error("activation_timeout", format!("Wait expired for operation {operation}; the accepted operation was not cancelled")));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
}

/// Owner decision 2026-09-25: what `start deployment --wait` concludes from
/// one status read once the start's own operation succeeded. `seen` holds the
/// instances observed Ready so far during this wait.
#[derive(Debug, PartialEq, Eq)]
enum Replicas {
    /// Every active instance has been Ready during the wait.
    AllReady,
    /// Some instance is still queued, starting or waking.
    Pending,
    /// An instance the start targets ended without becoming Ready.
    Failed(StructuredError),
}

fn replicas(deployment: &Value, seen: &mut std::collections::BTreeSet<u64>) -> Replicas {
    // A server that reports no instances: the start's operation is the answer.
    let Some(instances) = deployment["instances"].as_array() else {
        return Replicas::AllReady;
    };
    let mut pending = false;
    for instance in instances.iter().filter(|i| i["lifecycle"] != "retiring") {
        let index = instance["index"].as_u64().unwrap_or(0);
        let state = instance["observed_state"].as_str().unwrap_or("");
        if state == "ready" {
            seen.insert(index);
        }
        if seen.contains(&index) {
            continue;
        }
        // Found live 2026-10-04: a start that gave up is as final as a
        // failed one, though its operation stays pending until its deadline.
        let given_up = instance["latest_operation"]["given_up"] == true;
        match state {
            // Ended without becoming Ready: a start that could not be placed
            // before its deadline, a failed launch, or stopped meanwhile.
            _ if given_up || matches!(state, "stopped" | "failed" | "parked") => {
                let last_error = instance["last_error"].as_str().unwrap_or("");
                let reason = instance["latest_operation"]["reason"]
                    .as_str()
                    .filter(|_| state == "failed" || given_up)
                    .unwrap_or(last_error);
                let code = if last_error.starts_with("placement:") {
                    "insufficient_resources"
                } else {
                    failure_code(reason)
                };
                let why = if reason.is_empty() {
                    "status shows no reason".to_owned()
                } else {
                    reason.to_owned()
                };
                return Replicas::Failed(error(
                    code,
                    format!(
                        "Instance {index} of deployment {} did not become ready ({state}): {why}; the start is partial",
                        deployment["name"].as_str().or(deployment["id"].as_str()).unwrap_or("")
                    ),
                ));
            }
            _ => pending = true,
        }
    }
    if pending {
        Replicas::Pending
    } else {
        Replicas::AllReady
    }
}

/// SPEC §7.2 (found live 2026-10-09): a start refused because the host's
/// memory cannot hold it now (`insufficient_memory`,
/// `insufficient_device_memory`, with the figures) is a capacity block, as
/// `capacity_blocked` is (exit 4); any other failure is `operation_failed`.
fn failure_code(reason: &str) -> &'static str {
    match keystone_domain::diagnostics::classify(None, reason) {
        // ADR 0035 §13: too few identical GPUs is a capacity block too.
        Some("insufficient_memory" | "insufficient_device_memory" | "insufficient_gpus") => {
            "insufficient_resources"
        }
        _ => "operation_failed",
    }
}

/// ADR 0014 amendment A1: how far ahead a command's deadline lies. A start
/// takes `--initialize-timeout` when given, else the deployment's
/// `timeouts.initialize`; a stop takes the Stop window. The store refuses any
/// deadline beyond the request deadline (SPEC §6), so an override beyond it is
/// refused here, before anything is recorded or sent.
fn window(
    deployment: &Value,
    action: &str,
    initialize_timeout_ms: Option<i64>,
) -> Result<i64, StructuredError> {
    let windows = &deployment["timeouts"];
    let limit = windows["request_deadline_ms"].as_i64();
    // SPEC §6.5 (W5): a preinitialize starts each instance in turn, so it is
    // bounded by the request deadline, not one Initialize window.
    if action == "preinitialize" {
        return Ok(limit.unwrap_or(LEGACY_WINDOW_MS));
    }
    if action != "start" {
        return Ok(windows["stop_ms"].as_i64().unwrap_or(LEGACY_WINDOW_MS));
    }
    match initialize_timeout_ms {
        Some(ms) => match limit {
            Some(limit) if ms > limit => Err(error(
                "invalid_config",
                format!(
                    "--initialize-timeout {}s exceeds the deployment's request deadline of {}s",
                    ms / 1000,
                    limit / 1000
                ),
            )),
            _ => Ok(ms),
        },
        None => Ok(windows["initialize_ms"]
            .as_i64()
            .unwrap_or(LEGACY_WINDOW_MS)),
    }
}

/// Owner decision 2026-09-23: how long an evicting start's request may take:
/// until its deadline (the switch drains and releases before the start is
/// accepted), never less than the ordinary 30 s.
fn evict_bound(deadline_ms: i64) -> Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|now| i64::try_from(now.as_millis()).ok())
        .unwrap_or(0);
    let remaining = u64::try_from(deadline_ms.saturating_sub(now)).unwrap_or(0);
    Duration::from_millis(remaining).max(Duration::from_secs(30))
}

/// SPEC §13: a request identity names one intent; `--evict` is part of it.
/// Absent, the intent is unchanged from before the flag existed.
fn with_evict(mut intent: Value, evict: bool) -> Value {
    if evict {
        intent["evict"] = json!(true);
    }
    intent
}

/// SPEC §13: a request identity names one intent; an override is part of it.
/// Absent, the intent is unchanged from before overrides existed.
fn with_timeout(mut intent: Value, initialize_timeout_ms: Option<i64>) -> Value {
    if let Some(ms) = initialize_timeout_ms {
        intent["initialize_timeout_ms"] = json!(ms);
    }
    intent
}

/// SPEC §6.4: why the operation `--wait` observed failed, as status shows it:
/// the reason and hint of that operation where the deployment or one of its
/// instances reports it as its latest operation, else its closed error code
/// with that code's fixed hint, else only where to look.
/// Found live 2026-10-04: whether status records that `operation` gave up
/// (`latest_operation.given_up`, on the deployment or one of its instances).
fn gave_up(snapshot: &Value, operation: &str) -> bool {
    snapshot["deployments"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|d| {
            std::iter::once(&d["latest_operation"]).chain(
                d["instances"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|i| &i["latest_operation"]),
            )
        })
        .any(|op| op["id"] == operation && op["given_up"] == true)
}

fn failure_message(snapshot: &Value, operation: &str) -> String {
    let latest = snapshot["deployments"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|d| {
            std::iter::once(&d["latest_operation"]).chain(
                d["instances"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|i| &i["latest_operation"]),
            )
        })
        .find(|op| op["id"] == operation);
    let code = snapshot["operations"]
        .as_array()
        .and_then(|ops| ops.iter().find(|op| op["id"] == operation))
        .and_then(|op| op["error_code"].as_str());
    let reason = latest.and_then(|op| op["reason"].as_str());
    let hint = latest.and_then(|op| op["hint"].as_str()).or_else(|| {
        keystone_domain::diagnostics::classify(code, reason.unwrap_or_default())
            .and_then(keystone_domain::diagnostics::operator_hint)
    });
    let mut message = match (reason, code) {
        (Some(reason), _) => format!("Operation {operation} failed: {reason}"),
        (None, Some(code)) => format!("Operation {operation} failed: {code}"),
        (None, None) => return format!("Operation {operation} failed; inspect deployment status"),
    };
    if let Some(hint) = hint {
        message.push_str(&format!(" (hint: {hint})"));
    }
    message
}

/// A management refusal as the CLI reports it.
///
/// SPEC §14: structured errors keep their meaning. The server's closed code
/// selects the CLI class (and so the exit code): a capacity block is not an
/// invalid configuration, and a server fault is not the operator's input. The
/// server's own code prefixes the message so it stays visible either way.
pub(crate) fn refusal(status: reqwest::StatusCode, value: &Value) -> StructuredError {
    let server = value["error"]["code"].as_str().unwrap_or("");
    let code = match server {
        _ if status == reqwest::StatusCode::UNAUTHORIZED => "unauthorized",
        "desktop_scope_refused" => "unauthorized",
        "inference_key_name_invalid" => "inference_key_name_invalid",
        "inference_key_name_in_use" => "inference_key_name_in_use",
        "inference_key_limit" => "inference_key_limit",
        "inference_key_not_found" => "inference_key_not_found",
        "inference_key_last" => "inference_key_last",
        "capacity_blocked" | "startup_requires_empty_host" => "insufficient_resources",
        // Owner decision 2026-09-25: no allowed host is eligible for
        // placement; neither a capacity block nor the operator's input.
        "host_ineligible" => "host_ineligible",
        // ADR 0018 §7: the deploy named a runtime profile no allowed host
        // publishes; nothing was stored.
        "profile_not_published" => "profile_not_published",
        "reconciliation_required" => "unreconciled",
        // SPEC §6.4: a stop is still being confirmed; nothing was started.
        "still_stopping" => "still_stopping",
        "unsupported_capability" => "unsupported",
        "server_capability_missing:engine_install_v1" => {
            "server_capability_missing:engine_install_v1"
        }
        "host_capability_missing:engine_install_v1" => "host_capability_missing:engine_install_v1",
        keystone_config::registration::RETIRED_ENGINE_CODE => {
            keystone_config::registration::RETIRED_ENGINE_CODE
        }
        "not_found" => "not_found",
        "invalid_config"
        | "invalid_request"
        | "body_too_large"
        | "llamacpp_split_memory_unsupported" => "invalid_config",
        // ADR 0014 §7: the measured checkpoint does not resolve the revision's
        // memory; the configuration needs correcting (exit 2).
        "checkpoint_unusable" => "invalid_config",
        // A command whose response deadline passed may still complete; the
        // retry with the same request identity decides (SPEC §6.4).
        "deadline_exceeded" => "management_unavailable",
        "internal" => "internal",
        _ if status.is_server_error() && server.is_empty() => "internal",
        _ => "command_rejected",
    };
    let message = value["error"]["message"]
        .as_str()
        .unwrap_or("Management command rejected");
    // ADR 0014 §7: a start without `--wait` stays asynchronous; the refusal
    // says which command waits for the measurement.
    let message = if server == "checkpoint_digest_pending" || server == "model_source_pending" {
        format!("{message}; run the start again with --wait (`keystone start deployment <name> --wait`), which waits for the measurement and then starts")
    } else {
        message.to_owned()
    };
    if server.is_empty() {
        error(code, message)
    } else {
        error(code, format!("{server}: {message}"))
    }
}

/// ADR 0008: whether activation still waits for a declared remote source: no
/// host holds a verified copy and some attempt is not failed. A failed source
/// ends the wait, and the start that follows reports it (`model_source_failed`).
fn model_source_pending(deployment: &Value) -> bool {
    let Some(sources) = deployment["model_sources"].as_array() else {
        return false;
    };
    !sources.is_empty()
        && !sources.iter().any(|source| source["state"] == "verified")
        && sources.iter().any(|source| source["state"] != "failed")
}

/// Whether `deployment`, or any of its instances, is still stopping: a stop
/// run is queued or running and its cleanup is not yet verified.
/// ADR 0014 §7 (found live 2026-10-03): the closed diagnostics a host reports
/// for a checkpoint it will not measure until the deployment or the files
/// change. `start --wait` ends at once on one of them, with what it means,
/// instead of waiting out the Initialize window; a transient one (`changed`,
/// `io_error`, `host_unavailable`) is waited through.
fn unmeasurable(deployment: &Value, digest: &Value) -> Option<StructuredError> {
    let diagnostic = digest["diagnostic"].as_str()?;
    let meaning = match diagnostic {
        "invalid_root" => {
            "the model path is not a checkpoint directory the host can read: it must be a directory under the models directory, or an absolute path whose directory other users cannot write"
        }
        "unsafe_file" => {
            "the checkpoint holds a link that leaves its directory or names a directory, or a file that is not a regular file"
        }
        "too_large" => "the checkpoint exceeds the file, directory or depth bounds of a measurement",
        "unauthorized" => "the host does not allow this model source",
        "not_materializable" => {
            "the deployment's memory does not resolve with the measured weights; `keystone validate config --file <deployment.yaml>` shows why"
        }
        _ => return None,
    };
    let name = deployment["name"].as_str().unwrap_or("the deployment");
    Some(error(
        "invalid_config",
        format!(
            "the checkpoint of {name} could not be measured ({diagnostic}): {meaning}; nothing was started"
        ),
    ))
}

fn stopping(deployment: &Value) -> bool {
    deployment["observed_state"] == "stopping"
        || deployment["instances"]
            .as_array()
            .is_some_and(|items| items.iter().any(|i| i["observed_state"] == "stopping"))
}

impl Management {
    /// SPEC §6.4 (found live 2026-10-03): `start --wait` waits through a stop
    /// that is still being confirmed. Right after a revision redeploy the
    /// snapshot can already read stopped while the old engine's cleanup is
    /// unconfirmed, and the start is refused `still_stopping` (retryable).
    /// The refusal accepted nothing, so its saved body is dropped and a fresh
    /// one (with a fresh deadline) is sent once the stop settles, within the
    /// deployment's stop window. Any other refusal is returned as it was.
    async fn start_through_stops(
        &self,
        id: &str,
        instance: Option<u32>,
    ) -> Result<(Value, i64), StructuredError> {
        let mut until: Option<tokio::time::Instant> = None;
        let mut backoff = FIRST_BACKOFF;
        loop {
            let refused = match self.action_on(id, "start", instance).await {
                Err(refused) if refused.code == "still_stopping" => refused,
                result => return result,
            };
            let deadline = match until {
                Some(deadline) => deadline,
                None => {
                    let snapshot = self.snapshot().await?;
                    let current = deployment(&snapshot, id)?;
                    let window_ms = window(current, "stop", None)?;
                    let name = current["name"].as_str().unwrap_or(id);
                    eprintln!(
                        "Waiting for the stop of {name} to finish (at most {}s)",
                        window_ms / 1000
                    );
                    let deadline = tokio::time::Instant::now()
                        + Duration::from_millis(u64::try_from(window_ms).unwrap_or(0));
                    until = Some(deadline);
                    deadline
                }
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(refused);
            }
            if let Some(journal) = &self.journal {
                journal.forget("action")?;
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// SPEC §6.4: a start refused `runtime_retained` because the deployment
    /// is still stopping says so, and what to run, with its own exit code.
    /// Any other refusal is returned as it was.
    async fn still_stopping(&self, id: &str, refused: StructuredError) -> StructuredError {
        if !refused.message.starts_with("runtime_retained") {
            return refused;
        }
        let Ok(snapshot) = self.snapshot().await else {
            return refused;
        };
        match deployment(&snapshot, id) {
            Ok(current) if stopping(current) => {
                let name = current["name"].as_str().unwrap_or(id);
                error(
                    "still_stopping",
                    format!(
                        "{name} is still stopping; nothing was started. Retry in a moment, or run `keystone start deployment {name} --wait`, which waits for the stop to finish and then starts"
                    ),
                )
            }
            _ => refused,
        }
    }
}

fn deployment<'a>(snapshot: &'a Value, id: &str) -> Result<&'a Value, StructuredError> {
    snapshot["deployments"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["id"] == id || item["name"] == id)
        })
        .ok_or_else(|| error("not_found", "Deployment not found"))
}

pub async fn execute(command: &Command, state_dir: &Path) -> Result<Value, StructuredError> {
    execute_with_context(command, state_dir, None, None).await
}
pub async fn execute_with_context(
    command: &Command,
    state_dir: &Path,
    config: Option<&Path>,
    request_id: Option<&str>,
) -> Result<Value, StructuredError> {
    execute_with_options(command, state_dir, config, request_id, None).await
}

/// ADR 0014 amendment A1: as [`execute_with_context`], with the operator's
/// `--initialize-timeout` (milliseconds) for a start.
pub async fn execute_with_options(
    command: &Command,
    state_dir: &Path,
    config: Option<&Path>,
    request_id: Option<&str>,
    initialize_timeout_ms: Option<i64>,
) -> Result<Value, StructuredError> {
    execute_with_evict(
        command,
        state_dir,
        config,
        request_id,
        initialize_timeout_ms,
        false,
    )
    .await
}

/// Owner decision 2026-09-23: as [`execute_with_options`], with `--evict` for
/// `start deployment` and `start instance`.
pub async fn execute_with_evict(
    command: &Command,
    state_dir: &Path,
    config: Option<&Path>,
    request_id: Option<&str>,
    initialize_timeout_ms: Option<i64>,
    evict: bool,
) -> Result<Value, StructuredError> {
    execute_with_start_options(
        command,
        state_dir,
        config,
        request_id,
        initialize_timeout_ms,
        evict,
        false,
    )
    .await
}

/// The management endpoint, its admin credential and the request journal
/// root: the server's (`--config`) or the standalone role's.
pub(crate) fn management_context(
    state_dir: &Path,
    config: Option<&Path>,
) -> Result<(String, String, std::path::PathBuf), StructuredError> {
    // Owner decision 2026-09-26: `--config`, else KEYSTONE_CONFIG, else the
    // role running on this machine.
    let target = crate::local_role::resolve(state_dir, config)?;
    Ok((target.endpoint, target.token, target.journal_root))
}

/// Local administrator client for unjournaled management routes. Never
/// persist or replay a one-time inference key response (ADR 0050).
pub(crate) struct RoleClient {
    client: Client,
    endpoint: String,
    token: String,
}

impl RoleClient {
    pub(crate) fn new(state_dir: &Path, config: Option<&Path>) -> Result<Self, StructuredError> {
        Self::with_timeout(state_dir, config, Duration::from_secs(30))
    }

    pub(crate) fn with_timeout(
        state_dir: &Path,
        config: Option<&Path>,
        timeout: Duration,
    ) -> Result<Self, StructuredError> {
        let (endpoint, token, _) = management_context(state_dir, config)?;
        Self::at_with_timeout(endpoint, token, timeout)
    }

    pub(crate) fn at(endpoint: String, token: String) -> Result<Self, StructuredError> {
        Self::at_with_timeout(endpoint, token, Duration::from_secs(30))
    }

    fn at_with_timeout(
        endpoint: String,
        token: String,
        timeout: Duration,
    ) -> Result<Self, StructuredError> {
        let client = Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| error("internal", "Cannot build management client"))?;
        Ok(Self {
            client,
            endpoint,
            token,
        })
    }

    pub(crate) async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, StructuredError> {
        self.request_tracked(method, path, body, &mut false).await
    }

    /// A connection failure is known not to have delivered this request.
    /// Losing an established connection or a successful reply is ambiguous.
    pub(crate) async fn request_tracked(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        possibly_applied: &mut bool,
    ) -> Result<Value, StructuredError> {
        // Neither an installer operation nor a one-time key response can be
        // replayed through the CLI journal.
        let mut request = self
            .client
            .request(method, format!("{}{path}", self.endpoint))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let mut response = request.send().await.map_err(|e| {
            *possibly_applied = !e.is_connect() && !e.is_builder();
            error(
                "management_unavailable",
                if path.starts_with("/inference/keys") {
                    "Management request did not complete; list inference keys before retrying"
                } else {
                    "Management request did not complete; inspect the same operation before retrying"
                },
            )
        })?;
        let status = response.status();
        *possibly_applied =
            !status.is_client_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            error(
                "management_unavailable",
                "Management response was interrupted",
            )
        })? {
            if bytes.len().saturating_add(chunk.len()) > 16 * 1024 * 1024 {
                return Err(error("internal", "Management response exceeds its bound"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let parsed = serde_json::from_slice::<Value>(&bytes);
        let value = parsed.as_ref().ok();
        if path.starts_with("/inference/keys") {
            if status == reqwest::StatusCode::METHOD_NOT_ALLOWED
                || (status == reqwest::StatusCode::NOT_FOUND
                    && value.and_then(|v| v["error"]["code"].as_str())
                        != Some("inference_key_not_found"))
            {
                return Err(error("unsupported", "This role does not support named inference keys. Upgrade the server or standalone role."));
            }
        } else if installer_route_missing(status, path, value) {
            return Err(error("server_capability_missing:engine_install_v1",
                "server_capability_missing:engine_install_v1: upgrade the running management role to use engine installation"));
        }
        let value = parsed.map_err(|_| error("internal", "Invalid management response"))?;
        if !status.is_success() {
            return Err(refusal(status, &value));
        }
        Ok(value)
    }
}

fn installer_route_missing(status: reqwest::StatusCode, path: &str, value: Option<&Value>) -> bool {
    let code = value.and_then(|value| value["error"]["code"].as_str());
    let path = path.split('?').next().unwrap_or(path);
    let collection = path.ends_with("/engine-installs")
        || path.ends_with("/engine-installs/preview")
        || path.ends_with("/engine-installs/inputs");
    // ADR 0044 §4: an older server lacks routes, not a particular receipt.
    status == reqwest::StatusCode::METHOD_NOT_ALLOWED
        || (status == reqwest::StatusCode::NOT_FOUND
            && (code.is_none() || (collection && code == Some("not_found"))))
}

/// Owner decision 2026-09-25: host names for a table view, from the host
/// inventory. Best effort: an unreachable or older server, or a role without
/// an inventory, yields no names and the table shows host ids.
pub async fn host_names(state_dir: &Path, config: Option<&Path>) -> crate::table::HostNames {
    let Ok((endpoint, token, _)) = management_context(state_dir, config) else {
        return Default::default();
    };
    let Ok(client) = Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
    else {
        return Default::default();
    };
    let Ok(response) = client
        .get(format!("{endpoint}/hosts"))
        .bearer_auth(token)
        .send()
        .await
    else {
        return Default::default();
    };
    if !response.status().is_success() {
        return Default::default();
    }
    match response.json::<Value>().await {
        Ok(inventory) => crate::table::host_names(&inventory),
        Err(_) => Default::default(),
    }
}

/// SPEC §6.4: as [`execute_with_evict`], with `--wait` for `start deployment`
/// and `start instance`: the start's operation is observed to its end, and a
/// failure reports the reason and hint status shows for it.
pub async fn execute_with_start_options(
    command: &Command,
    state_dir: &Path,
    config: Option<&Path>,
    request_id: Option<&str>,
    initialize_timeout_ms: Option<i64>,
    evict: bool,
    wait_start: bool,
) -> Result<Value, StructuredError> {
    let (endpoint, token, journal_root) = management_context(state_dir, config)?;
    let mut api = Management {
        client: Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| error("internal", "Cannot build management client"))?,
        token,
        endpoint,
        journal: None,
        initialize_timeout_ms,
        evict,
        wait_start,
    };
    match command {
        // ADR 0046 / T59: exactly one cached read; no /hosts or engine calls.
        Command::DesktopStatus => {
            let value = api.request(Method::GET, "/desktop/status", None).await?;
            if !crate::desktop_watch::compatible(&value, false) {
                return Err(error(
                    "unsupported_capability",
                    "Upgrade needed: this role does not provide compatible cached desktop status",
                ));
            }
            Ok(value)
        }
        Command::Deploy {
            file: Some(file),
            revision: Some(expected),
            hf_endpoint,
            engine_env,
            ..
        } => {
            // SPEC §14: an explicit, revision-aware update of the deployment
            // the file names. The server refuses a stale revision
            // (`revision_conflict`) and replays an exact retry by request id.
            let mut config =
                read_deployment_file(file, hf_endpoint.as_deref(), state_dir, config).await?;
            apply_engine_env(&mut config, engine_env)?;
            let name = config["name"]
                .as_str()
                .ok_or_else(|| error("invalid_config", "Deployment file names no deployment"))?
                .to_owned();
            api.begin_request(
                &journal_root,
                request_id,
                json!({"command":"revise","config":config,"expected_revision":expected}),
            )?;
            let path = match api
                .journal
                .as_ref()
                .and_then(|j| j.saved("revise").ok().flatten())
            {
                Some(saved) => saved.path,
                None => {
                    let snapshot = api.snapshot().await?;
                    let id = deployment(&snapshot, &name)?["id"]
                        .as_str()
                        .ok_or_else(|| error("internal", "Missing deployment identity"))?
                        .to_owned();
                    format!("/deployments/{id}")
                }
            };
            let (status, value) = api
                .exchange(
                    Method::PUT,
                    &path,
                    Some((
                        "revise",
                        json!({"config": config, "expected_revision": expected}),
                    )),
                )
                .await?;
            if !status.is_success() {
                return Err(refusal(status, &value));
            }
            Ok(value)
        }
        Command::Deploy {
            file: Some(file),
            activate,
            wait,
            revision: None,
            hf_endpoint,
            engine_env,
        } => {
            let mut config =
                read_deployment_file(file, hf_endpoint.as_deref(), state_dir, config).await?;
            apply_engine_env(&mut config, engine_env)?;
            api.begin_request(
                &journal_root,
                request_id,
                with_timeout(
                    json!({"command":"deploy","config":config,"activate":activate}),
                    initialize_timeout_ms,
                ),
            )?;
            let receipt = api
                .request(
                    Method::POST,
                    "/deployments",
                    Some(json!({"config": config, "activate": false})),
                )
                .await?;
            if !activate {
                // ADR 0014 §7: the deploy stays asynchronous; say what starts it.
                let mut receipt = receipt;
                if receipt["checkpoint_digest"] == "pending" {
                    let name = config["name"].as_str().unwrap_or("<name>");
                    receipt["notice"] = json!(format!(
                        "the checkpoint digest of {name} is being measured; `keystone start deployment {name} --wait` waits for it and starts the deployment"
                    ));
                }
                return Ok(receipt);
            }
            let id = receipt["deployment_id"]
                .as_str()
                .ok_or_else(|| error("internal", "Missing deployment identity"))?;
            let activation = async {
                // ADR 0014 §7: `--activate` waits for a new checkpoint's digest.
                api.await_activation_inputs(id).await?;
                let (action, deadline) = api.action(id, "start").await?;
                if *wait {
                    api.wait_all(action, deadline).await
                } else {
                    Ok(action)
                }
            }
            .await;
            activation.map_err(|mut failure: StructuredError| {
                let name = config["name"].as_str().unwrap_or(id);
                let revision = receipt["revision"].as_str().unwrap_or("1");
                let file = file.to_string_lossy().replace('\'', "'\\''");
                write!(
                    &mut failure.message,
                    "; deployment {name} ({id}) was created and still exists; activation did not complete. Inspect it with `keystone status deployment {id}`; retry with `keystone start deployment {id} --wait`; replace its configuration with `keystone deploy model --revision {revision} --file '{file}'`; or remove it with `keystone delete deployment {id} --stop`. Accepted work is not cancelled, and deletion still requires verified cleanup"
                )
                .expect("writing to a string cannot fail");
                failure
            })
        }
        Command::Deploy { .. } => Err(error(
            "invalid_config",
            "Use deploy model --file <deployment.yaml>",
        )),
        Command::Lifecycle {
            action,
            deployment: id,
        } => {
            // SPEC §6.3 (W5): park and preinitialize are deployment actions
            // like start and stop.
            let action = match action {
                LifecycleAction::Start => "start",
                LifecycleAction::Stop => "stop",
                LifecycleAction::Park => "park",
                LifecycleAction::Preinitialize => "preinitialize",
            };
            api.begin_request(
                &journal_root,
                request_id,
                with_evict(
                    with_timeout(
                        json!({"command":action,"deployment":id}),
                        initialize_timeout_ms,
                    ),
                    evict && action == "start",
                ),
            )?;
            // ADR 0014 §7: `start --wait` waits for a new checkpoint's digest.
            if api.wait_start && action == "start" {
                api.await_activation_inputs(id).await?;
            }
            let started = if api.wait_start && action == "start" {
                api.start_through_stops(id, None).await
            } else {
                api.action(id, action).await
            };
            let (receipt, deadline) = match started {
                Err(refused) if action == "start" => {
                    return Err(api.still_stopping(id, refused).await)
                }
                result => result?,
            };
            if api.wait_start && action == "start" {
                return api.wait_all(receipt, deadline).await;
            }
            Ok(receipt)
        }
        // SPEC §6.3 (W6): removes the routes and the deployment after verified
        // cleanup. Plain, it is refused while anything is still held; with
        // `--stop` it first stops every instance and waits for that cleanup.
        Command::Delete {
            deployment: id,
            stop: false,
        } => {
            api.begin_request(
                &journal_root,
                request_id,
                json!({"command":"delete","deployment":id}),
            )?;
            api.action(id, "delete").await.map(|(receipt, _)| receipt)
        }
        Command::Delete {
            deployment: id,
            stop: true,
        } => {
            api.begin_request(
                &journal_root,
                request_id,
                json!({"command":"delete","deployment":id,"stop":true}),
            )?;
            delete::delete_after_stop(&api, id).await
        }
        Command::InstanceLifecycle {
            action,
            deployment: id,
            instance,
        } => {
            let action = match action {
                LifecycleAction::Start => "start",
                LifecycleAction::Stop => "stop",
                _ => return Err(error("unsupported", "Lifecycle action unavailable")),
            };
            api.begin_request(
                &journal_root,
                request_id,
                with_evict(
                    with_timeout(
                        json!({"command":action,"deployment":id,"instance":instance}),
                        initialize_timeout_ms,
                    ),
                    evict && action == "start",
                ),
            )?;
            // ADR 0014 §7: `start --wait` waits for a new checkpoint's digest.
            if api.wait_start && action == "start" {
                api.await_activation_inputs(id).await?;
            }
            let started = if api.wait_start && action == "start" {
                api.start_through_stops(id, Some(*instance)).await
            } else {
                api.action_on(id, action, Some(*instance)).await
            };
            let (receipt, deadline) = match started {
                Err(refused) if action == "start" => {
                    return Err(api.still_stopping(id, refused).await)
                }
                result => result?,
            };
            if api.wait_start && action == "start" {
                return api.wait(receipt, deadline).await;
            }
            Ok(receipt)
        }
        Command::Status {
            deployment: id,
            watch: false,
        }
        | Command::Inspect {
            resource: Resource::Deployment,
            id: Some(id),
            effective: false,
        } => {
            let mut view = deployment(&api.snapshot().await?, id)?.clone();
            // ADR 0008 (owner decision 2026-09-23): the embedded host's engine
            // installation (registered fingerprint, drift). A server that does
            // not report one leaves the view as it was.
            if let Ok((status, body)) = api.exchange(Method::GET, "/installation", None).await {
                if status.is_success() && body["installation"].is_object() {
                    // Owner decision 2026-10-01: show what actually runs, the
                    // installation the deployment's pinned profile names.
                    let pinned = match view["id"].as_str() {
                        Some(deployment_id) => api
                            .exchange(
                                Method::GET,
                                &format!("/deployments/{deployment_id}/effective-config"),
                                None,
                            )
                            .await
                            .ok()
                            .filter(|(status, _)| status.is_success())
                            .map(|(_, effective)| effective["effective"]["profile"].clone()),
                        None => None,
                    };
                    if let Some(pinned) = pinned.filter(Value::is_object) {
                        let (installation, note) = pinned_installation(&body, &pinned);
                        view["installation"] = installation;
                        if let Some(note) = note {
                            view["engine_note"] = json!(note);
                        }
                    }
                } else if status.is_success() && body["installation"].is_null() {
                    // SPEC §8 (amended 2026-10-01): a role with no engine says how to add one.
                    view["engine"] = json!(NO_ENGINE);
                }
            }
            // Design §9: the inference listener's bind and authentication,
            // so status repeats the start warning. A server that does not
            // report one leaves the view as it was.
            if let Ok((status, body)) = api.exchange(Method::GET, "/inference-listener", None).await
            {
                if status.is_success() && body["inference_listener"].is_object() {
                    view["inference_listener"] = body["inference_listener"].clone();
                }
                // ADR 0037 §13: the role's tracing status, per role.
                if status.is_success() && body["tracing"].is_object() {
                    view["tracing"] = body["tracing"].clone();
                }
            }
            // SPEC §17 (M80): the deployment's latency distributions (router,
            // host ingress and engine tiers). A server without the view, or an
            // id the filter would refuse, leaves the view as it was.
            // The view is keyed by deployment id, so a status by name asks
            // for the id it resolved to (found live 2026-09-24, M80).
            if let Some(path) = latency_path(&view) {
                if let Ok((status, body)) = api.exchange(Method::GET, &path, None).await {
                    if status.is_success() {
                        if let Some(latency) = latency_of(&view, &body) {
                            view["latency"] = latency;
                        }
                    }
                }
            }
            // ADR 0028 §15: each group member's host check findings, from
            // its host's live session in the host inventory (the snapshot
            // holds durable state only). A server without them leaves the
            // members as they were.
            if has_group_members(&view) {
                if let Ok((status, inventory)) = api.exchange(Method::GET, "/hosts", None).await {
                    if status.is_success() {
                        add_member_warnings(&mut view, &inventory);
                    }
                }
            }
            // ADR 0033 §9: each instance's LMCache cache figures (used
            // bytes, lookups, hits), from its server's latest sample in the
            // load read. A server without the view, or an instance whose
            // server has not reported, leaves the instance as it was.
            if has_lmcache(&view) {
                if let Some(id) = view["id"].as_str().map(str::to_owned) {
                    if let Ok((status, load)) = api
                        .exchange(Method::GET, &format!("/metrics/load?deployment={id}"), None)
                        .await
                    {
                        if status.is_success() {
                            add_lmcache_figures(&mut view, &load);
                        }
                    }
                }
            }
            Ok(view)
        }
        // SPEC §8.2: the resolved configuration and its provenance, with
        // secrets redacted by the server.
        Command::Inspect {
            resource: Resource::Deployment,
            id: Some(id),
            effective: true,
        } => {
            let snapshot = api.snapshot().await?;
            let view = deployment(&snapshot, id)?;
            let deployment_id = view["id"]
                .as_str()
                .ok_or_else(|| error("internal", "Deployment has no id"))?
                .to_owned();
            let path = format!("/deployments/{deployment_id}/effective-config");
            let (status, mut body) = api.exchange(Method::GET, &path, None).await?;
            if !status.is_success() {
                return Err(refusal(status, &body));
            }
            // ADR 0034 §4: each instance's LMCache pool as its launch got
            // it, its basis and its warning, from the snapshot status reads.
            if let Some(lmcache) = effective_lmcache(view) {
                body["lmcache"] = lmcache;
            }
            Ok(body)
        }
        Command::List {
            resource: ListResource::Deployments,
        } => Ok(api.snapshot().await?["deployments"].clone()),
        _ => Err(error(
            "unsupported",
            "Requested management view is not implemented",
        )),
    }
}

/// What `status deployment` says on a role with no engine.
pub const NO_ENGINE: &str = "none: run `keystone engine add <path>`";

/// ADR 0034 §4: `inspect deployment --effective-config` shows each
/// instance's LMCache as its launch got it: on, its pool, where the size
/// came from and on what basis, the tokens it keeps, its warning and
/// whether it runs certified; or off and why. The same stored launch
/// status reads; `None` when no instance has a launch with LMCache planned.
fn effective_lmcache(deployment: &Value) -> Option<Value> {
    const KEPT: [&str; 10] = [
        "state",
        "reason",
        "message",
        "pool_bytes",
        "pool_source",
        "pool_basis",
        "pool_tokens",
        "warning",
        "certified",
        "uncertified",
    ];
    let instances: Vec<Value> = deployment["instances"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|instance| {
            let lmcache = instance["lmcache"].as_object()?;
            let mut kept = serde_json::Map::new();
            kept.insert("instance".into(), instance["index"].clone());
            for key in KEPT {
                if let Some(value) = lmcache.get(key) {
                    kept.insert(key.into(), value.clone());
                }
            }
            Some(Value::Object(kept))
        })
        .collect();
    (!instances.is_empty()).then_some(Value::Array(instances))
}

fn has_group_members(deployment: &Value) -> bool {
    deployment["instances"]
        .as_array()
        .is_some_and(|instances| instances.iter().any(|i| i["members"].is_array()))
}

fn has_lmcache(deployment: &Value) -> bool {
    deployment["instances"]
        .as_array()
        .is_some_and(|instances| instances.iter().any(|i| i["lmcache"]["state"] == "on"))
}

/// ADR 0033 §9: sets `used_bytes`, `lookups` and `hits` on each instance
/// whose LMCache is on, from the same instance (index and generation) in a
/// `GET /metrics/load` answer, when its server's last scrape answered. A
/// figure the server did not report stays absent: unknown, never zero.
pub fn add_lmcache_figures(deployment: &mut Value, load: &Value) {
    let Some(reported) = load["deployments"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["deployment_id"] == deployment["id"])
        .and_then(|d| d["instances"].as_array())
        .cloned()
    else {
        return;
    };
    let Some(instances) = deployment
        .get_mut("instances")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for instance in instances {
        if instance["lmcache"]["state"] != "on" {
            continue;
        }
        // The snapshot carries the generation as a decimal string.
        let generation = instance["generation"]
            .as_str()
            .and_then(|g| g.parse::<i64>().ok());
        let Some(sample) = reported
            .iter()
            .find(|r| r["index"] == instance["index"] && r["generation"].as_i64() == generation)
            .map(|r| &r["lmcache"])
            .filter(|s| s["scrape_ok"] == true)
        else {
            continue;
        };
        for field in ["used_bytes", "lookups", "hits"] {
            if sample[field].is_u64() {
                instance["lmcache"][field] = sample[field].clone();
            }
        }
    }
}

/// ADR 0028 §3, §15: sets each group member's `warnings` to the findings its
/// host's live session reports (`host_tuning_warning:<item>`, and under
/// `require_rdma` the refusals), from a `GET /hosts` answer. A member whose
/// host reports none gets an empty list.
pub fn add_member_warnings(deployment: &mut Value, inventory: &Value) {
    let findings = |host: &str| -> Value {
        inventory["hosts"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|h| h["host_id"] == host)
            .and_then(|h| h["session"]["group"]["findings"].as_array())
            .map(|found| Value::Array(found.iter().filter(|f| f.is_string()).cloned().collect()))
            .unwrap_or_else(|| json!([]))
    };
    let Some(instances) = deployment
        .get_mut("instances")
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    for instance in instances {
        let Some(members) = instance.get_mut("members").and_then(Value::as_array_mut) else {
            continue;
        };
        for member in members {
            let host = member["host"].as_str().unwrap_or_default().to_owned();
            member["warnings"] = findings(&host);
        }
    }
}

/// The installation a deployment actually runs, from the embedded host's
/// `/installation` view and the deployment's pinned effective profile (ADR
/// 0018: a deployment is never re-resolved). The registered installation with
/// the pinned executable, else the pinned engine as it is, marked
/// `unregistered`, with a note naming the registered version to redeploy to.
pub fn pinned_installation(view: &Value, pinned: &Value) -> (Value, Option<String>) {
    let installations = view["installations"].as_array();
    let executable = pinned["executable"].as_str().unwrap_or_default();
    if let Some(found) = installations
        .into_iter()
        .flatten()
        .find(|installation| installation["executable"].as_str() == Some(executable))
    {
        return (found.clone(), None);
    }
    let engine = pinned["engine"].as_str().unwrap_or("unknown");
    let current = installations
        .into_iter()
        .flatten()
        .find(|installation| installation["profile"].as_str() == Some(engine))
        .or_else(|| {
            view["installation"]
                .is_object()
                .then_some(&view["installation"])
        });
    let profile = current
        .and_then(|c| c["profile"].as_str())
        .unwrap_or(engine);
    let mut note = format!("pinned to an engine no longer registered as {profile}");
    if let Some(version) = current
        .and_then(|c| c["version"].as_str())
        .filter(|v| !v.is_empty())
    {
        note.push_str(&format!("; redeploy to use {version}"));
    }
    let installation = json!({
        "profile": engine,
        "executable": executable,
        "version": pinned["build_fingerprint"],
        "state": "unregistered",
    });
    (installation, Some(note))
}

/// ADR 0028 §2.1: the environment variable that carries `--engine-env`
/// entries, `K=V;K=V`.
pub const ENGINE_ENV_VAR: &str = "KEYSTONE_ENGINE_ENV";

/// ADR 0028 §2.1, owner rule (every setting three ways): the entries of the
/// `--engine-env` flags and of `KEYSTONE_ENGINE_ENV` (`K=V` separated by `;`,
/// each split on its first `=`, empty entries ignored). For one name the flag
/// wins, so a name given by flag and by variable is no conflict. A flag
/// repeated for one name stays in the result twice, which
/// [`merge_engine_env`] refuses.
pub fn engine_env_with_channels(
    flags: &[(String, String)],
    variable: Option<&str>,
) -> Result<Vec<(String, String)>, EnvRefusal> {
    let mut merged = flags.to_vec();
    let mut from_variable: Vec<(String, String)> = Vec::new();
    for entry in variable
        .unwrap_or_default()
        .split(';')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        let (name, value) = crate::grammar::parse_env_flag(entry)
            .map_err(|detail| EnvRefusal::Invalid(format!("{ENGINE_ENV_VAR}: {detail}")))?;
        if from_variable.iter().any(|(seen, _)| *seen == name) {
            return Err(EnvRefusal::Conflict(name));
        }
        if !flags.iter().any(|(flagged, _)| *flagged == name) {
            from_variable.push((name, value));
        }
    }
    merged.extend(from_variable);
    Ok(merged)
}

/// ADR 0028 §2.1: the entries by flag or variable go under
/// `engine_config.env` of a deployment document. An owned name is refused
/// before anything is sent (rule 1); a name already in the document, or
/// given twice, is a conflict (rule 5). Approval is decided where the
/// profile is known, at resolution.
pub fn merge_engine_env(
    document: &mut Value,
    flags: &[(String, String)],
) -> Result<(), EnvRefusal> {
    if flags.is_empty() {
        return Ok(());
    }
    let mut added = serde_json::Map::new();
    for (name, value) in flags {
        if is_owned(name) {
            return Err(EnvRefusal::Reserved(name.clone()));
        }
        if document["engine_config"]["env"].get(name).is_some() || added.contains_key(name) {
            return Err(EnvRefusal::Conflict(name.clone()));
        }
        added.insert(name.clone(), Value::String(value.clone()));
    }
    let root = document
        .as_object_mut()
        .ok_or_else(|| EnvRefusal::Invalid("a deployment document must be a mapping".into()))?;
    let engine_config = root
        .entry("engine_config")
        .or_insert_with(|| Value::Object(Default::default()));
    let env = engine_config
        .as_object_mut()
        .ok_or_else(|| EnvRefusal::Invalid("engine_config must be a mapping".into()))?
        .entry("env")
        .or_insert_with(|| Value::Object(Default::default()));
    env.as_object_mut()
        .ok_or_else(|| EnvRefusal::Invalid("engine_config.env must be a mapping".into()))?
        .extend(added);
    Ok(())
}

/// The flags and `KEYSTONE_ENGINE_ENV` merged into `config` (see
/// [`engine_env_with_channels`], [`merge_engine_env`]).
fn apply_engine_env(config: &mut Value, flags: &[(String, String)]) -> Result<(), StructuredError> {
    let variable = std::env::var(ENGINE_ENV_VAR).ok();
    engine_env_with_channels(flags, variable.as_deref())
        .and_then(|entries| merge_engine_env(config, &entries))
        .map_err(|refusal| error("invalid_config", refusal.code()))
}

/// A deployment document from `--file`, bounded and strictly parsed, with
/// the defaults a minimal file leaves out (owner decision 2026-09-25,
/// `crate::deployment_file`).
async fn read_deployment_file(
    file: &std::path::Path,
    hf_endpoint: Option<&str>,
    state_dir: &Path,
    config: Option<&Path>,
) -> Result<Value, StructuredError> {
    // Owner rule 2026-09-25: `--hf-endpoint` > `KEYSTONE_HF_ENDPOINT` >
    // `HF_ENDPOINT` > the role document's `model_sources.huggingface_endpoint`
    // > Hugging Face.
    let endpoint = crate::deployment_file::pin_endpoint(hf_endpoint, state_dir, config)?;
    let host = crate::deployment_file::preparation_host(state_dir, config);
    crate::deployment_file::prepare(
        &crate::deployment_file::read_text(file)?,
        &endpoint,
        host.as_ref(),
    )
    .await
}

/// SPEC §17 (M80): the latency view query for a resolved deployment view, by
/// its id; `None` when the view carries no id the filter would accept.
fn latency_path(view: &Value) -> Option<String> {
    let id = view["id"].as_str()?;
    (!id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
    .then(|| format!("/metrics/latency?deployment={id}"))
}

/// The view's own entry in a latency report, matched by deployment id.
fn latency_of(view: &Value, body: &Value) -> Option<Value> {
    let id = view["id"].as_str()?;
    body["deployments"]
        .as_array()?
        .iter()
        .find(|d| d["deployment_id"] == id)
        .map(|entry| entry["instances"].clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(timeouts: Value) -> Value {
        json!({"id": "d", "timeouts": timeouts})
    }

    /// ADR 0014 amendment A1: a start takes the deployment's Initialize
    /// timeout, an override wins within the request deadline, and a stop takes
    /// the Stop window, which never exceeds the request deadline.
    // T20
    #[test]
    fn a_start_takes_the_deployment_timeout_unless_overridden() {
        let d = status(
            json!({"request_deadline_ms": 600_000, "initialize_ms": 300_000, "stop_ms": 600_000}),
        );
        assert_eq!(window(&d, "start", None).unwrap(), 300_000);
        assert_eq!(window(&d, "start", Some(540_000)).unwrap(), 540_000);
        assert_eq!(window(&d, "stop", Some(540_000)).unwrap(), 600_000);
        let refused = window(&d, "start", Some(600_001)).unwrap_err();
        assert_eq!(refused.code, "invalid_config");
    }

    /// A server that reports no timeouts keeps the previous fixed window.
    // T08
    #[test]
    fn an_older_server_keeps_the_previous_window() {
        let d = json!({"id": "d"});
        assert_eq!(window(&d, "start", None).unwrap(), LEGACY_WINDOW_MS);
        assert_eq!(window(&d, "stop", None).unwrap(), LEGACY_WINDOW_MS);
        assert_eq!(window(&d, "start", Some(1_200_000)).unwrap(), 1_200_000);
    }

    // T21 T39 (ADR 0028 §3, §15): each group member gets its own host's
    // check findings from the host inventory, a host without any an empty
    // list; a single-host status is not touched and asks nothing more.
    #[test]
    fn group_members_get_their_hosts_check_findings() {
        let mut view = json!({"instances": [{"index": 0, "members": [
            {"host": "01HOSTA", "node_rank": 0}, {"host": "01HOSTB", "node_rank": 1}]}]});
        let inventory = json!({"hosts": [
            {"host_id": "01HOSTA", "session": {"group": {"peer_address": "192.0.2.10",
                "findings": []}}},
            {"host_id": "01HOSTB", "session": {"group": {"peer_address": "192.0.2.11",
                "findings": ["host_tuning_warning:compaction"]}}}]});
        assert!(has_group_members(&view));
        add_member_warnings(&mut view, &inventory);
        assert_eq!(view["instances"][0]["members"][0]["warnings"], json!([]));
        assert_eq!(
            view["instances"][0]["members"][1]["warnings"],
            json!(["host_tuning_warning:compaction"])
        );
        let single = json!({"instances": [{"index": 0, "host_id": "01HOSTA"}]});
        assert!(!has_group_members(&single));
        let mut touched = single.clone();
        add_member_warnings(&mut touched, &inventory);
        assert_eq!(touched, single);
    }

    /// SPEC §17 (found live 2026-09-24, M80): `status deployment <name>` asked
    /// the latency view for the name, which the server keys by deployment id,
    /// so every live M80 cell recorded no router, ingress or engine series.
    // T40
    #[test]
    fn the_latency_view_is_read_by_the_deployment_id_even_when_named() {
        let view = json!({"id": "01M38MBH6X88H5YSYEWH1QSYZ7", "name": "sb-4-bn"});
        assert_eq!(
            latency_path(&view).as_deref(),
            Some("/metrics/latency?deployment=01M38MBH6X88H5YSYEWH1QSYZ7")
        );
        let body = json!({"deployments": [
            {"deployment_id": "other", "instances": [{"instance": 9}]},
            {"deployment_id": "01M38MBH6X88H5YSYEWH1QSYZ7", "instances": [{"instance": 0}]}
        ]});
        assert_eq!(latency_of(&view, &body), Some(json!([{"instance": 0}])));
        // A view without a well-formed id asks nothing.
        assert_eq!(latency_path(&json!({"name": "x"})), None);
        assert_eq!(latency_path(&json!({"id": "a b"})), None);
    }

    /// SPEC §14: a management refusal keeps its structured meaning. A capacity
    /// block, an unreconciled owner or a server fault must not exit as an
    /// invalid configuration, and the server's own code stays visible.
    // T08 T29
    #[test]
    fn a_refusal_keeps_the_servers_error_class() {
        use crate::output::ExitCode;
        use reqwest::StatusCode;
        let body = |code: &str| json!({"error": {"code": code, "message": "why"}});
        let cases = [
            (
                StatusCode::BAD_REQUEST,
                "llamacpp_split_memory_unsupported",
                ExitCode::INVALID_CONFIG,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "capacity_blocked",
                ExitCode::INSUFFICIENT_RESOURCES,
            ),
            (
                StatusCode::CONFLICT,
                "startup_requires_empty_host",
                ExitCode::INSUFFICIENT_RESOURCES,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "reconciliation_required",
                ExitCode::UNRECONCILED,
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                ExitCode::INTERNAL,
            ),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "unsupported_capability",
                ExitCode::UNSUPPORTED,
            ),
            (
                StatusCode::GATEWAY_TIMEOUT,
                "deadline_exceeded",
                ExitCode::INTERNAL,
            ),
            (StatusCode::NOT_FOUND, "not_found", ExitCode::INVALID_CONFIG),
            (
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                ExitCode::UNAUTHORIZED,
            ),
            (
                StatusCode::CONFLICT,
                "revision_conflict",
                ExitCode::INVALID_CONFIG,
            ),
            // Owner decision 2026-09-25: not a capacity block, not bad input.
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "host_ineligible",
                ExitCode::HOST_INELIGIBLE,
            ),
            // SPEC §6.4: a stop still being confirmed; retry once it settles.
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "still_stopping",
                ExitCode::STILL_STOPPING,
            ),
        ];
        let split = refusal(
            StatusCode::BAD_REQUEST,
            &body("llamacpp_split_memory_unsupported"),
        );
        assert_eq!(split.code, "invalid_config");
        for (status, code, exit) in cases {
            let refused = refusal(status, &body(code));
            assert_eq!(refused.exit_code(), exit, "{code}");
            assert!(
                refused.message.contains(code),
                "{code}: {}",
                refused.message
            );
            assert!(
                refused.message.contains("why"),
                "{code}: {}",
                refused.message
            );
        }
        // A 5xx without a recognised code is a server fault, not bad input.
        let bare = refusal(StatusCode::BAD_GATEWAY, &json!({}));
        assert_eq!(bare.exit_code(), ExitCode::INTERNAL);
    }

    /// ADR 0014 §7 (found live on a 16 GB card): a start refused because the
    /// revision's memory does not resolve with the measured weights exits as
    /// an invalid configuration (2) and names the reason; a closed device
    /// refusal keeps its own exit (4).
    // T14 T26
    #[test]
    fn an_unusable_checkpoint_exits_as_a_configuration_refusal() {
        use crate::output::ExitCode;
        use reqwest::StatusCode;
        let reason = "unsupported combination at `engine_config.memory.kv_cache`: the derived KV \
                      cache (request_bytes=21474836480 minus weight_bytes=17179869184 minus \
                      margin_bytes=8589934592) is not positive (derived_kv_cache_bytes=-4294967296)";
        let message = format!(
            "The checkpoint measured to its digest, but this revision's memory does not resolve with the measured weights: {reason}. Deploy a corrected configuration (a new revision); `keystone status deployment <name>` shows the reason"
        );
        let refused = refusal(
            StatusCode::CONFLICT,
            &json!({"error": {"code": "checkpoint_unusable", "message": message}}),
        );
        assert_eq!(refused.exit_code(), ExitCode::INVALID_CONFIG);
        assert_eq!(
            refused.to_string(),
            format!("error [invalid_config]: checkpoint_unusable: {message}")
        );
        let device = refusal(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({"error": {"code": "capacity_blocked",
                "message": "insufficient_device_memory: the deployment needs 21 bytes"}}),
        );
        assert_eq!(device.exit_code(), ExitCode::INSUFFICIENT_RESOURCES);
        assert_eq!(
            device.message,
            "capacity_blocked: insufficient_device_memory: the deployment needs 21 bytes"
        );
    }

    /// SPEC §13: the override is part of a recovered command's intent.
    // T08
    #[test]
    fn the_override_is_part_of_the_intent_only_when_given() {
        let base = json!({"command": "start", "deployment": "d"});
        assert_eq!(with_timeout(base.clone(), None), base);
        assert_eq!(
            with_timeout(base, Some(60_000))["initialize_timeout_ms"],
            60_000
        );
    }

    /// SPEC §6.4: `--wait` reports why the operation it waited on failed:
    /// the reason and hint status shows for that operation, from the
    /// deployment's or an instance's latest operation; otherwise its closed
    /// error code; otherwise only where to look.
    // T08 T29
    #[test]
    fn a_failed_wait_prints_the_reason_and_hint() {
        let snapshot = json!({
            "deployments": [{"id": "d", "latest_operation": {"id": "other", "state": "running"},
                "instances": [{"index": 0, "latest_operation": {"id": "op", "kind": "initialize", "state": "failed",
                    "error_code": "launch_failed",
                    "reason": "host policy refused the launch before any effect: capability_missing:deep_park",
                    "hint": "declare residency restart_only"}}]}],
            "operations": [{"id": "op", "state": "failed", "error_code": "launch_failed"},
                           {"id": "bare", "state": "failed", "error_code": "startup_requires_empty_host"},
                           {"id": "silent", "state": "failed"}]
        });
        let message = failure_message(&snapshot, "op");
        assert!(
            message.contains("capability_missing:deep_park"),
            "{message}"
        );
        assert!(
            message.contains("hint: declare residency restart_only"),
            "{message}"
        );
        let bare = failure_message(&snapshot, "bare");
        assert!(bare.contains("startup_requires_empty_host"), "{bare}");
        assert!(bare.contains("--evict"), "{bare}");
        assert_eq!(
            failure_message(&snapshot, "silent"),
            "Operation silent failed; inspect deployment status"
        );
    }

    // T22: both old snapshots without hints and code-only failures stay actionable.
    #[test]
    fn placement_failures_print_specific_hints() {
        for code in [
            "placement_inventory_changed",
            "placement_mapping_missing",
            "placement_digest_mismatch",
            "placement_observation_failed",
            "placement_mismatch",
        ] {
            let snapshot = json!({
                "deployments": [{"latest_operation": {
                    "id": "op", "reason": format!("engine exited before readiness; {code}")
                }}],
                "operations": [{"id": "op", "error_code": "launch_failed"},
                               {"id": "bare", "error_code": code}]
            });
            for operation in ["op", "bare"] {
                let message = failure_message(&snapshot, operation);
                assert!(message.contains(code), "{message}");
                assert!(
                    message.contains(keystone_domain::diagnostics::operator_hint(code).unwrap())
                );
                assert_eq!(failure_code(&message), "operation_failed");
            }
        }
    }
    // T67 (SPEC §13.3): a start refused for an incomplete local source names
    // the closed code and says what to add, from the recorded reason alone
    // (an older snapshot without a hint) or from the server's hint.
    #[test]
    fn an_incomplete_source_refusal_is_named_with_its_hint() {
        for code in [
            "source_incomplete:config",
            "source_incomplete:tokenizer",
            "source_incomplete:draft_config",
        ] {
            let reason = format!("host policy refused the launch before any effect: {code}");
            let snapshot = json!({
                "deployments": [{"latest_operation": {"id": "op", "reason": reason}}],
                "operations": [{"id": "op", "error_code": "launch_failed"}]
            });
            let message = failure_message(&snapshot, "op");
            assert!(message.contains(code), "{message}");
            assert!(message.contains(keystone_domain::diagnostics::operator_hint(code).unwrap()));
            assert_eq!(failure_code(&message), "operation_failed");
        }
    }

    // T08 T55: a terminal build timeout retains the ordinary failed-wait
    // exit class, while its typed operation code selects actionable guidance.
    #[test]
    fn a_kernel_build_timeout_wait_has_the_failed_launch_exit_class_and_hint() {
        let snapshot = json!({
            "operations": [{"id": "op", "state": "failed", "error_code": "kernel_build_timeout"}]
        });
        let message = failure_message(&snapshot, "op");
        assert!(message.contains("kernel_build_timeout"), "{message}");
        assert!(message.contains(
            keystone_domain::diagnostics::operator_hint("kernel_build_timeout").unwrap()
        ));
        assert_eq!(failure_code(&message), "operation_failed");
        assert_eq!(
            error(failure_code(&message), message).exit_code(),
            crate::output::ExitCode::INTERNAL
        );
    }

    /// SPEC §6.4: `--wait` observes its operation through transient status
    /// failures. Two 503s from the snapshot are retried with backoff and the
    /// wait still reports the succeeded operation; a non-retryable refusal
    /// ends it at once.
    // T08 T38
    #[tokio::test]
    async fn wait_retries_a_transient_snapshot_failure() {
        use axum::{routing, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let reads = Arc::new(AtomicUsize::new(0));
        let counted = reads.clone();
        let app = Router::new()
            .route(
                "/management/v1/snapshot",
                routing::get(move || {
                    let read = counted.fetch_add(1, Ordering::SeqCst) + 1;
                    async move {
                        match read {
                            1 | 2 => (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                Json(json!({"error": {"code": "snapshot_unavailable", "retryable": true}})),
                            ),
                            _ => (
                                axum::http::StatusCode::OK,
                                Json(json!({
                                    "operations": [{"id": "op", "state": "succeeded"}],
                                    "deployments": [{"id": "d", "observed_state": "ready"}],
                                })),
                            ),
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let api = Management {
            client: Client::builder().no_proxy().build().unwrap(),
            token: "token".into(),
            endpoint: format!("http://{address}/management/v1"),
            journal: None,
            initialize_timeout_ms: None,
            evict: false,
            wait_start: true,
        };
        let deadline = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            + 30_000;
        let receipt = json!({"operation_id": "op", "deployment_id": "d"});
        let done = api.wait(receipt, deadline).await.unwrap();
        assert_eq!(done["deployment"]["observed_state"], "ready");
        assert_eq!(reads.load(Ordering::SeqCst), 3);

        // A refusal that is not transient ends the wait at once.
        let denied = Router::new().route(
            "/management/v1/snapshot",
            routing::get(|| async {
                (
                    axum::http::StatusCode::UNAUTHORIZED,
                    Json(json!({"error": {"code": "unauthenticated", "retryable": false}})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, denied).await.unwrap() });
        let api = Management {
            endpoint: format!("http://{address}/management/v1"),
            ..api
        };
        let refused = api
            .wait(
                json!({"operation_id": "op", "deployment_id": "d"}),
                deadline,
            )
            .await
            .unwrap_err();
        assert_eq!(refused.code, "unauthorized");
    }

    // T45: ADR 0033 §§9, 12. `status deployment` merges into each instance's
    // `lmcache` object (as the store's snapshot serializes it) the cache
    // figures of its server's latest sample in the load read (as the router
    // composes it from the controller's load table): for the same index and
    // generation only, from a scrape that answered. A failed scrape, a sample
    // the instance's own host did not report, an off instance and a missing
    // read leave the figures out, and every line still reads.
    #[test]
    fn status_merges_each_instances_lmcache_figures_and_renders_its_line() {
        use keystone_controller::load_table::LoadTable;
        use keystone_protocol::reports::{LmcacheSample, LoadReport};
        use keystone_router::{admission::InFlight, capacity::capacity_report};
        use keystone_store::snapshot::{DeploymentCapacity, InstanceCapacity, InstanceLmcache};
        const GIB: i64 = 1 << 30;
        const MIB: i64 = 1 << 20;
        const NOW: i64 = 1_800_000_000_000;
        let on = InstanceLmcache {
            state: "on".into(),
            reason: None,
            message: None,
            server: Some("running".into()),
            pool_bytes: Some(4 * GIB),
            overhead_bytes: Some(800 * MIB),
            device_bytes: Some(0),
            held_kv_bytes: None,
            charge_bytes: Some(4 * GIB + 800 * MIB),
            measured: Some(true),
            certified: Some(true),
            uncertified: None,
            pool_source: None,
            pool_tokens: None,
            pool_basis: None,
            warning: None,
        };
        let off = InstanceLmcache {
            state: "off".into(),
            reason: Some("engine_version_unsupported".into()),
            message: Some("this engine version does not support LMCache".into()),
            server: None,
            pool_bytes: None,
            overhead_bytes: None,
            device_bytes: None,
            held_kv_bytes: None,
            charge_bytes: None,
            measured: None,
            certified: None,
            uncertified: None,
            pool_source: None,
            pool_tokens: None,
            pool_basis: None,
            warning: None,
        };
        // The snapshot carries an instance's generation as a decimal string.
        let instance = |index: u32, generation: i64, host: &str, lmcache: &InstanceLmcache| {
            json!({"index": index, "generation": generation.to_string(), "host_id": host,
                "observed_state": "ready", "lifecycle": "active",
                "lmcache": serde_json::to_value(lmcache).unwrap()})
        };
        let pristine = json!({"id": "dep-1", "name": "chat", "observed_state": "ready",
            "instances": [instance(0, 7, "h1", &on), instance(1, 8, "h2", &on),
                instance(2, 9, "h1", &off), instance(3, 10, "h2", &on)]});
        assert!(has_lmcache(&pristine));

        let sample = |generation: i64, scrape_ok: bool| LmcacheSample {
            deployment_id: "dep-1".into(),
            generation,
            owned_handle: format!("launch-{generation}"),
            sampled_at_ms: NOW,
            scrape_ok,
            used_bytes: scrape_ok.then_some(1_395_864_371),
            usage_ppm: scrape_ok.then_some(325_000),
            inflight_bytes: None,
            alloc_failures: None,
            lookups: scrape_ok.then_some(260),
            hits: scrape_ok.then_some(212),
            l2_bytes: None,
            rss_bytes: None,
            device_bytes: None,
        };
        let loads = LoadTable::new();
        let report = |host: &str, lmcache: Vec<LmcacheSample>| LoadReport {
            host_id: host.into(),
            samples: Vec::new(),
            lmcache,
        };
        // h1 reports instance 0's server, and a sample for instance 3,
        // which runs on h2; h2 reports instance 1's failed scrape.
        loads
            .accept(
                "h1",
                report("h1", vec![sample(7, true), sample(10, true)]),
                NOW,
            )
            .unwrap();
        loads
            .accept("h2", report("h2", vec![sample(8, false)]), NOW)
            .unwrap();
        let capacity = |index: u32, generation: i64, host: &str| InstanceCapacity {
            index,
            host_id: Some(host.into()),
            generation: Some(generation),
            observed_state: "ready".into(),
        };
        let load = capacity_report(
            &[DeploymentCapacity {
                id: "dep-1".into(),
                name: "chat".into(),
                max_running: None,
                request_limit: None,
                instances: vec![
                    capacity(0, 7, "h1"),
                    capacity(1, 8, "h2"),
                    capacity(2, 9, "h1"),
                    capacity(3, 10, "h2"),
                ],
            }],
            &InFlight::default(),
            32,
            Some(&loads),
            NOW + 500,
        );
        let mut view = pristine.clone();
        add_lmcache_figures(&mut view, &load);
        let figures = |view: &Value, index: usize| {
            let lmcache = &view["instances"][index]["lmcache"];
            ["used_bytes", "lookups", "hits"].map(|field| lmcache[field].clone())
        };
        assert_eq!(
            figures(&view, 0),
            [json!(1_395_864_371_u64), json!(260), json!(212)]
        );
        for index in 1..4 {
            assert_eq!(
                figures(&view, index),
                [Value::Null, Value::Null, Value::Null]
            );
            assert_eq!(
                view["instances"][index], pristine["instances"][index],
                "{index}"
            );
        }

        let out = crate::table::render(
            crate::table::View::Status,
            &view,
            &crate::table::HostNames::new(),
        );
        let lines: Vec<&str> = out.lines().filter(|l| l.starts_with("LMCache")).collect();
        assert_eq!(
            lines,
            [
                "LMCache   instance 0 on: pool 4.0 GiB, used 1.3 GiB, overhead 800 MiB (measured), \
                 charged 4.8 GiB, server running, 212 hits / 260 lookups",
                "LMCache   instance 1 on: pool 4.0 GiB, overhead 800 MiB (measured), \
                 charged 4.8 GiB, server running",
                "LMCache   instance 2 off: this engine version does not support LMCache",
                "LMCache   instance 3 on: pool 4.0 GiB, overhead 800 MiB (measured), \
                 charged 4.8 GiB, server running",
            ],
            "{out}"
        );

        // A server without the load read, or one that answered for another
        // deployment, leaves the status as the snapshot had it.
        let other = json!({"deployments": [{"deployment_id": "dep-2",
            "instances": load["deployments"][0]["instances"].clone()}]});
        for unread in [json!({}), other] {
            let mut view = pristine.clone();
            add_lmcache_figures(&mut view, &unread);
            assert_eq!(view, pristine);
        }
        // A deployment with LMCache off everywhere asks for no load read.
        assert!(!has_lmcache(
            &json!({"instances": [instance(0, 7, "h1", &off)]})
        ));
    }

    // T45 (ADR 0034 §§3a, 4, 5): status names an automatic pool's basis, says
    // when LMCache runs uncertified, and shows the pool's warning on its own
    // line below; an instance off with `park_unqualified` suggests nothing
    // about `restart_only`. `inspect deployment --effective-config` carries
    // each instance's pool, basis, warning and certification from the same
    // status, and `deploy` warns of the uncertified run and the short pool.
    #[test]
    fn status_inspect_and_deploy_show_the_pool_basis_uncertified_run_and_warning() {
        use keystone_store::snapshot::InstanceLmcache;
        const GIB: i64 = 1 << 30;
        const MIB: i64 = 1 << 20;
        let warning = "the LMCache pool (12 GiB) keeps about 55,900 tokens after eviction; one \
                       full context of 65,536 tokens needs 15 GiB: raise host_kv_limit or set \
                       lmcache_pool";
        let why = "vLLM 0.32.0 / qwen3 / NVIDIA GB10 / deep is not in the qualified table";
        let on = |pool: i64, basis: &str, tokens: u64, warning: Option<&str>, why: Option<&str>| {
            InstanceLmcache {
                state: "on".into(),
                reason: None,
                message: None,
                server: Some("running".into()),
                pool_bytes: Some(pool),
                overhead_bytes: Some(1280 * MIB),
                device_bytes: Some(0),
                held_kv_bytes: None,
                charge_bytes: Some(pool + 1280 * MIB),
                measured: Some(false),
                certified: Some(why.is_none()),
                uncertified: why.map(str::to_owned),
                pool_source: Some("auto".into()),
                pool_tokens: Some(tokens),
                pool_basis: Some(basis.into()),
                warning: warning.map(str::to_owned),
            }
        };
        let off = InstanceLmcache {
            state: "off".into(),
            reason: Some("park_unqualified".into()),
            message: Some(
                "not qualified with deep park on vLLM 0.32.0 / llama / NVIDIA GB10".into(),
            ),
            server: None,
            pool_bytes: None,
            overhead_bytes: None,
            device_bytes: None,
            held_kv_bytes: None,
            charge_bytes: None,
            measured: None,
            certified: None,
            uncertified: None,
            pool_source: None,
            pool_tokens: None,
            pool_basis: None,
            warning: None,
        };
        let instance = |index: u32, lmcache: &InstanceLmcache| {
            json!({"index": index, "generation": "1", "host_id": "h1",
                "observed_state": "ready", "lifecycle": "active",
                "lmcache": serde_json::to_value(lmcache).unwrap()})
        };
        let view = json!({"id": "dep-1", "name": "chat", "observed_state": "ready",
            "revision": "1", "ready_instances": 3, "desired_instances": 3,
            "instances": [
                instance(0, &on(8 * GIB,
                    "auto: one 32,768-token context of qwen3 at 144 KiB per token",
                    37_282, None, None)),
                instance(1, &on(12 * GIB,
                    "auto: one 65,536-token context of qwen3 at 144 KiB per token",
                    55_924, Some(warning), Some(why))),
                instance(2, &off)]});
        let status = crate::table::render(
            crate::table::View::Status,
            &view,
            &crate::table::HostNames::new(),
        );
        let lines: Vec<&str> = status
            .lines()
            .filter(|l| l.starts_with("LMCache") || l.starts_with("warning:"))
            .collect();
        assert_eq!(
            lines,
            [
                "LMCache   instance 0 on: pool 8.0 GiB (auto: one 32,768-token context of qwen3 \
                 at 144 KiB per token), overhead 1.2 GiB (allowance), charged 9.2 GiB, server \
                 running",
                &format!(
                    "LMCache   instance 1 on (uncertified: {why}): pool 12.0 GiB (auto: one \
                     65,536-token context of qwen3 at 144 KiB per token), overhead 1.2 GiB \
                     (allowance), charged 13.2 GiB, server running"
                ),
                &format!("warning: {warning}"),
                "LMCache   instance 2 off: not qualified with deep park on vLLM 0.32.0 / llama / \
                 NVIDIA GB10",
            ],
            "{status}"
        );
        assert!(!status.contains("restart_only"), "{status}");

        let effective = effective_lmcache(&view).unwrap();
        assert_eq!(effective[1]["instance"], 1);
        assert_eq!(effective[1]["pool_bytes"], 12 * GIB);
        assert_eq!(effective[1]["pool_source"], "auto");
        assert_eq!(effective[1]["pool_tokens"], 55_924);
        assert_eq!(effective[1]["warning"], warning);
        assert_eq!(effective[1]["certified"], false);
        assert_eq!(effective[1]["uncertified"], why);
        assert_eq!(effective[0]["certified"], true);
        assert!(effective[0].get("warning").is_none());
        assert_eq!(effective[2]["state"], "off");
        assert_eq!(effective[2]["reason"], "park_unqualified");
        assert!(effective_lmcache(&json!({"instances": [{"index": 0}]})).is_none());

        let deploy = crate::views::render(
            &crate::grammar::Command::Deploy {
                file: Some(std::path::PathBuf::from("chat.yaml")),
                activate: true,
                wait: true,
                revision: None,
                hf_endpoint: None,
                engine_env: vec![],
            },
            &json!({"receipt": {}, "deployment": view}),
            &crate::views::Context {
                names: &crate::table::HostNames::new(),
                deployment_name: None,
            },
        );
        let warnings: Vec<&str> = deploy
            .lines()
            .filter(|l| l.starts_with("warning:"))
            .collect();
        assert_eq!(
            warnings,
            [
                format!("warning: instance 1: LMCache runs uncertified: {why}"),
                format!("warning: instance 1: {warning}"),
            ],
            "{deploy}"
        );
    }
}
#[cfg(test)]
mod installer_route_tests {
    use super::*;

    // T58: missing feature routes are named, but missing durable identities
    // and host selectors retain the management API's actual refusal.
    #[test]
    fn capability_absence_is_not_receipt_absence() {
        let missing = json!({"error": {"code": "not_found"}});
        assert!(installer_route_missing(
            reqwest::StatusCode::NOT_FOUND,
            "/hosts/standalone/engine-installs",
            Some(&missing)
        ));
        assert!(installer_route_missing(
            reqwest::StatusCode::METHOD_NOT_ALLOWED,
            "/hosts/standalone/engine-installs/id/uninstall",
            None
        ));
        assert!(installer_route_missing(
            reqwest::StatusCode::NOT_FOUND,
            "/hosts/standalone/engine-installs/id/uninstall",
            None
        ));
        assert!(!installer_route_missing(
            reqwest::StatusCode::NOT_FOUND,
            "/hosts/standalone/engine-installs/id/uninstall",
            Some(&missing)
        ));
        assert!(!installer_route_missing(
            reqwest::StatusCode::NOT_FOUND,
            "/operations/id?host=standalone",
            Some(&missing)
        ));
        assert!(!installer_route_missing(
            reqwest::StatusCode::NOT_FOUND,
            "/hosts/missing/engine-installs",
            Some(&json!({"error": {"code": "host_not_found"}}))
        ));
    }
}
