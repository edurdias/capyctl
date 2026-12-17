//! Owner decision 2026-09-25: every YAML setting of a role is settable three
//! ways. The generic overrides (`--set path=value`, `KEYSTONE_SET__PATH=value`)
//! are parsed and applied by `keystone_config::setting_overrides`; this module
//! gathers the named flags and variables of one run and refuses a run whose
//! named form and generic override of one setting disagree.

use std::path::PathBuf;

use keystone_config::setting_overrides::{NamedLayer, NamedValue, SettingOverrides, Source};
use keystone_config::{ConfigError, ConfigKind};

use crate::grammar::Invocation;

/// The variable naming the state root.
pub const STATE_DIR_ENV: &str = "KEYSTONE_STATE_DIR";

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

/// The named flags of `invocation`, in their YAML form.
pub fn flag_layer(invocation: &Invocation) -> NamedLayer {
    NamedLayer {
        models: invocation.model_overrides.clone(),
        engines: invocation.engine_overrides.clone(),
        inference_bind: invocation.listen.map(|address| address.to_string()),
        inference_auth: invocation.no_inference_auth.then(|| "none".to_owned()),
        management_bind: invocation
            .management_listen
            .map(|address| address.to_string()),
        // ADR 0040 §1: a switch; absent states nothing.
        management_remote: invocation.management_remote.then_some(true),
        state_dir: invocation.state_dir.clone(),
        // ADR 0028 §11: in its YAML form, whole seconds as `<n>s`.
        group_stall_timeout: invocation.group_stall_timeout.map(duration_text),
    }
}

/// A duration as a YAML value states it: `<n>s` in whole seconds, else
/// `<n>ms`.
fn duration_text(duration: std::time::Duration) -> String {
    if duration.subsec_millis() == 0 {
        format!("{}s", duration.as_secs())
    } else {
        format!("{}ms", duration.as_millis())
    }
}

/// The named variables of the process environment, in their YAML form. A
/// malformed engine or model variable is refused with its name, as the role
/// itself refuses it.
pub fn env_layer() -> Result<NamedLayer, ConfigError> {
    Ok(NamedLayer {
        models: keystone_config::model_settings::ModelOverrides::from_process_env()?,
        engines: keystone_config::engine_settings::EngineOverrides::from_process_env()?,
        inference_bind: env(crate::roles::INFERENCE_ADDR_ENV)
            .or_else(|| env(crate::roles::DEPRECATED_INFERENCE_ADDR_ENV)),
        inference_auth: env(crate::exposure::INFERENCE_AUTH_ENV),
        management_bind: env(crate::roles::MANAGEMENT_ADDR_ENV)
            .or_else(|| env(crate::roles::DEPRECATED_MANAGEMENT_ADDR_ENV)),
        // ADR 0040 §1: a malformed value is refused with the variable's name.
        management_remote: env(crate::roles::MANAGEMENT_REMOTE_ENV)
            .map(|value| {
                keystone_config::engine_settings::boolean(
                    crate::roles::MANAGEMENT_REMOTE_ENV,
                    &value,
                )
            })
            .transpose()?,
        state_dir: env(STATE_DIR_ENV).map(PathBuf::from),
        // ADR 0028 §11: a malformed value is refused with the variable's name.
        group_stall_timeout: env(keystone_config::remote_roles::GROUP_STALL_TIMEOUT_ENV)
            .map(|value| {
                keystone_config::remote_roles::group_stall_timeout_value(
                    keystone_config::remote_roles::GROUP_STALL_TIMEOUT_ENV,
                    &value,
                )
                .map(|_| value)
            })
            .transpose()?,
    })
}

/// The effective named value of each setting: a flag over its variable.
pub fn named_values(kind: ConfigKind, flags: &NamedLayer, env: &NamedLayer) -> Vec<NamedValue> {
    let mut named = flags.values(kind, Source::Flag);
    for value in env.values(kind, Source::Env) {
        if !named.iter().any(|flag| flag.path == value.path) {
            named.push(value);
        }
    }
    named
}

/// The generic overrides of this run for a `kind` document: `--set` (`sets`)
/// over `KEYSTONE_SET__…`. A setting stated by its named flag or variable and by
/// a generic override must agree, or the run is refused.
pub fn role_overrides(
    kind: ConfigKind,
    sets: &[String],
    flags: &NamedLayer,
) -> Result<SettingOverrides, ConfigError> {
    let overrides = SettingOverrides::from_process(kind, sets)?;
    let environment_layer = env_layer().map_err(|mut error| {
        if error.path == keystone_config::remote_roles::GROUP_STALL_TIMEOUT_ENV {
            error.path = if kind == ConfigKind::Standalone {
                "server.groups.stall_timeout"
            } else {
                "groups.stall_timeout"
            }
            .into();
            error.detail.push_str(&format!(
                " (set by {})",
                keystone_config::remote_roles::GROUP_STALL_TIMEOUT_ENV
            ));
        }
        error
    })?;
    let named = named_values(kind, flags, &environment_layer);
    overrides.check_named(&named)?;
    // ADR 0040 §1: listener authorization and bind must be applied together,
    // before validation (including an off-box bind stated in YAML).
    let mut environment: Vec<(String, String)> = std::env::vars()
        .filter(|(key, _)| key.starts_with(keystone_config::setting_overrides::SET_ENV_PREFIX))
        .collect();
    for value in named {
        if value.path.ends_with("listeners.management.remote")
            || value.path.ends_with("listeners.management.bind")
        {
            let key = format!(
                "{}{}",
                keystone_config::setting_overrides::SET_ENV_PREFIX,
                value.path.replace('.', "__").to_uppercase()
            );
            if !environment
                .iter()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(&key))
            {
                let text = value
                    .value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.value.to_string());
                environment.push((key, text));
            }
        }
    }
    SettingOverrides::parse(kind, sets, &environment)
}

/// A configuration error as the roles print it: `<path>: <detail>`.
pub fn describe(error: &ConfigError) -> String {
    if error.path.is_empty() {
        error.detail.clone()
    } else {
        format!("{}: {}", error.path, error.detail)
    }
}

/// Owner decision 2026-09-25: `keystone config show`. The effective
/// configuration of a role, each value with its source (`default`, `yaml`,
/// `env`, `flag` or `set`), by the precedence the role itself applies:
/// `--set` > `KEYSTONE_SET__…` > named flag > named variable > YAML > default.
///
/// The document is `--config` (else `KEYSTONE_CONFIG`), whose `kind` is the role;
/// else the role's document on this machine (`--role`, default the one role
/// found there, else standalone), which may not exist yet (its settings are
/// then the defaults). The overridden document is validated as the start validates it,
/// and a named form that disagrees with a generic override is refused, so a
/// `config show` that succeeds is what the start would run with. Nothing is
/// written.
pub fn config_show(
    invocation: &Invocation,
    role: Option<crate::grammar::Role>,
    sets: &[String],
    state_root: &std::path::Path,
) -> Result<serde_json::Value, crate::output::StructuredError> {
    use crate::grammar::Role;
    use serde_json::json;
    let invalid = |message: String| crate::output::StructuredError {
        code: "invalid_config",
        message,
        retry_after_ms: None,
    };
    let named = crate::engine::named_role_document(invocation.config.as_deref(), &env);
    let role_kind = |role: Role| match role {
        Role::Server => ConfigKind::Server,
        Role::Host => ConfigKind::Host,
        Role::Standalone => ConfigKind::Standalone,
    };
    let (kind, path) = match &named {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| invalid(format!("{}: {e}", path.display())))?;
            let document = keystone_config::parse_document(&text)
                .map_err(|e| invalid(format!("{}: {}", path.display(), describe(&e))))?;
            let kind: ConfigKind = document["kind"]
                .as_str()
                .unwrap_or_default()
                .parse()
                .map_err(|_| {
                    invalid(format!(
                        "{}: not a role document (kind: server, host or standalone)",
                        path.display()
                    ))
                })?;
            if let Some(role) = role {
                if role_kind(role) != kind {
                    return Err(invalid(format!(
                        "{} is a {} document, not a {} one",
                        path.display(),
                        kind.as_str(),
                        role_kind(role).as_str()
                    )));
                }
            }
            (kind, path.clone())
        }
        // Owner decision 2026-09-26: without a named document, the role
        // running on this machine (the host's recorded document included),
        // else standalone, the first run's role.
        None => match role {
            Some(role) => (
                role_kind(role),
                crate::local_role::role_document(state_root, role),
            ),
            None => match crate::local_role::detected_role(state_root)? {
                Some((role, path)) => (role_kind(role), path),
                None => (
                    ConfigKind::Standalone,
                    state_root.join("config/standalone.yaml"),
                ),
            },
        },
    };
    if !keystone_config::setting_overrides::is_role_kind(kind) {
        return Err(invalid(format!(
            "{}: config show reads role documents (server, host, standalone), not a {} document",
            path.display(),
            kind.as_str()
        )));
    }
    let located = |e: ConfigError| invalid(format!("{}: {}", path.display(), describe(&e)));
    let stated = match std::fs::read_to_string(&path) {
        Ok(text) => Some(keystone_config::parse_document(&text).map_err(located)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && named.is_none() => None,
        Err(e) => return Err(invalid(format!("{}: {e}", path.display()))),
    };
    let flags = flag_layer(invocation);
    let overrides = role_overrides(kind, sets, &flags).map_err(located)?;
    // The overridden document is validated as the role validates it.
    let base = stated.clone().unwrap_or_else(
        || json!({"schema_version": 1, "kind": kind.as_str(), "name": kind.as_str()}),
    );
    overrides
        .apply_and_validate(base)
        .map_err(|e| located(overrides.annotate(e)))?;
    let env_values = env_layer().map_err(located)?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    // ADR 0040 §10: the merge a host's configuration route shares.
    Ok(keystone_agent::host_admin::effective_config(
        kind,
        &path,
        stated.as_ref(),
        keystone_agent::host_admin::ConfigLayers {
            env: &env_values,
            flags: &flags,
            overrides: &overrides,
        },
        home.as_deref(),
        state_root,
    ))
}

/// `config show` as a table: SETTING, VALUE, SOURCE, after a line naming the
/// role and its document.
pub fn render_table(value: &serde_json::Value) -> String {
    let rows: Vec<Vec<String>> = value["settings"]
        .as_array()
        .map(|settings| {
            settings
                .iter()
                .map(|setting| {
                    vec![
                        setting["path"].as_str().unwrap_or_default().to_owned(),
                        keystone_config::setting_overrides::display(&setting["value"]),
                        setting["source"].as_str().unwrap_or_default().to_owned(),
                    ]
                })
                .collect()
        })
        .unwrap_or_default();
    format!(
        "{} ({})\n{}",
        value["role"].as_str().unwrap_or_default(),
        value["document"]
            .as_str()
            .map(|path| format!("document {path}"))
            .unwrap_or_else(|| "no document; defaults".to_owned()),
        crate::table::table(&["SETTING", "VALUE", "SOURCE"], &rows)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // T03 / ADR 0040: named listener flags authorize YAML before validation.
    #[test]
    fn management_flags_are_applied_before_listener_validation() {
        for (kind, prefix) in [
            (ConfigKind::Standalone, "server."),
            (ConfigKind::Server, ""),
        ] {
            let flags = NamedLayer {
                management_remote: Some(true),
                ..Default::default()
            };
            let overrides = role_overrides(kind, &[], &flags).unwrap();
            let mut document = if kind == ConfigKind::Standalone {
                json!({"server": {"listeners": {"management": {"bind": "0.0.0.0:7443"}}}})
            } else {
                json!({"listeners": {"management": {"bind": "0.0.0.0:7443"}}})
            };
            overrides.apply(&mut document).unwrap();
            let pointer = format!("/{}listeners/management", prefix.replace('.', "/"));
            let block = document.pointer(&pointer).unwrap();
            assert!(keystone_config::standalone::listener_remote(block, "remote").unwrap());
            assert!(keystone_config::standalone::management_address(
                block["bind"].as_str().unwrap(),
                true,
            )
            .is_some());
        }
    }
}
