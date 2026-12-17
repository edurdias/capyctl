//! Pure startup configuration checks behind the non-following, no-atime boundary.
use std::io::{self, Read};
use std::path::Path;

use keystone_config::setting_overrides::SettingOverrides;
use keystone_config::{ConfigError, ConfigErrorCode, ConfigKind};

use super::{readonly, Report};
use crate::grammar::{Invocation, PreflightRole};

fn invalid(report: &mut Report, error: ConfigError) {
    // Diagnostics must never echo the document, override values or credentials.
    report.check(
        "configuration",
        "refused",
        "invalid_config",
        format!(
            "role document is invalid at {} ({}); use validate config for document diagnostics",
            error.path, error.code,
        ),
        2,
    );
}

fn runtime_override(path: &str) -> ConfigError {
    ConfigError::new(
        ConfigErrorCode::UnsupportedCombination,
        path,
        "invalid runtime override",
    )
}

fn validate(
    text: &str,
    config_dir: &Path,
    root: &Path,
    role: PreflightRole,
    overrides: &SettingOverrides,
    invocation: &Invocation,
) -> Result<(), ConfigError> {
    if role == PreflightRole::Standalone {
        // resolve_startup validates the saved document before applying overrides.
        keystone_config::strict_yaml::validate(text, ConfigKind::Standalone)?;
    }
    let document = keystone_config::parse_document(text)
        .and_then(|document| overrides.apply_and_validate(document))?;
    let env = |name: &str| std::env::var(name).ok();
    match role {
        PreflightRole::Standalone => {
            keystone_config::standalone::check_honoured(&document, config_dir, root)?;
            // Exactly the values startup resolves; never resolve a provider, engine
            // installation, registered profile, tracing headers or observed capacity.
            let server_invalid = |mut error: ConfigError| {
                if !error.path.starts_with("KEYSTONE_") {
                    error.path.insert_str(0, "server.");
                }
                error
            };
            keystone_config::remote_roles::switch_drain_timeout(&document["server"])
                .map_err(server_invalid)?;
            keystone_config::remote_roles::idle_timeouts(&document["server"])
                .map_err(server_invalid)?;
            keystone_config::remote_roles::timing_header(&document["server"])
                .map_err(server_invalid)?;
            keystone_config::standalone::inference_bind(&document)?;
            keystone_config::standalone::management_listener(&document)?;
            keystone_config::standalone::inference_auth(&document, false)?;
            keystone_config::remote_roles::server_groups(&document["server"])
                .and_then(|groups| groups.with_overrides(None, &env))
                .map_err(server_invalid)?;
            keystone_config::tracing::standalone_tracing(&document)?;
            // The standalone executable checks this separately before booting.
            keystone_config::remote_roles::drain_timeout(&document)?;
            crate::roles::inference_override(invocation.listen)
                .map_err(|_| runtime_override("server.listeners.inference.bind"))?;
            crate::exposure::effective_inference_auth(
                keystone_config::standalone::InferenceAuth::ApiKey,
                invocation.no_inference_auth,
            )
            .map_err(|_| runtime_override("server.listeners.inference.authentication"))?;
            let listener = keystone_config::standalone::management_listener(&document)?;
            let remote = crate::roles::management_remote_override(invocation.management_remote)
                .map_err(|_| runtime_override("server.listeners.management.remote"))?
                .unwrap_or(listener.remote);
            crate::roles::management_override(invocation.management_listen, remote)
                .map_err(|_| runtime_override("server.listeners.management.bind"))?;
        }
        PreflightRole::Server => {
            let config = keystone_config::remote_roles::ServerConfig::parse(&document.to_string())?
                .with_group_stall_timeout(invocation.group_stall_timeout, &env)?
                // A server's explicit --state-dir replaces its document's state
                // and identity directories only after document validation, as at start.
                .with_state_dir(root.to_path_buf());
            let address =
                crate::roles::effective_inference_address(config.inference, invocation.listen)
                    .map_err(|_| runtime_override("listeners.inference.bind"))?;
            let config = config.with_inference(address)?;
            crate::exposure::effective_inference_auth(
                config.inference_auth,
                invocation.no_inference_auth,
            )
            .map_err(|_| runtime_override("listeners.inference.authentication"))?;
            let remote = crate::roles::management_remote_override(invocation.management_remote)
                .map_err(|_| runtime_override("listeners.management.remote"))?;
            let address = crate::roles::management_override(
                invocation.management_listen,
                remote.unwrap_or(config.management_remote),
            )
            .map_err(|_| runtime_override("listeners.management.bind"))?;
            if address.is_some() || remote.is_some() {
                config.with_management(address, remote)?;
            }
        }
    }
    Ok(())
}

pub(super) fn check(
    report: &mut Report,
    root: &Path,
    role: PreflightRole,
    named: Option<&Path>,
    invocation: &Invocation,
) -> bool {
    let kind = match role {
        PreflightRole::Standalone => ConfigKind::Standalone,
        PreflightRole::Server => ConfigKind::Server,
    };
    let overrides = match crate::settings::role_overrides(
        kind,
        &invocation.sets,
        &crate::settings::flag_layer(invocation),
    ) {
        Ok(overrides) => overrides,
        Err(error) => {
            invalid(report, error);
            return false;
        }
    };
    let implicit = root.join("config").join(format!("{}.yaml", kind.as_str()));
    let path = named.unwrap_or(&implicit);
    let before = match readonly::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if named.is_some() {
                report.check(
                    "configuration",
                    "refused",
                    "invalid_config",
                    "the explicit role document does not exist",
                    2,
                );
                return false;
            }
            if role == PreflightRole::Server {
                let credentials = root.join("identity/server-credentials.json");
                match readonly::metadata(&credentials) {
                    Ok(_) => {
                        report.check(
                            "configuration",
                            "refused",
                            "invalid_config",
                            "Server identity already exists; use its saved configuration",
                            2,
                        );
                        return false;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        report.io("configuration", error);
                        return false;
                    }
                }
            }
            // Render only the real startup template in memory. This never calls
            // generation, reads entropy, or prepares a directory or credentials.
            let template = match role {
                PreflightRole::Standalone => keystone_config::defaults::render_standalone(root),
                PreflightRole::Server => {
                    keystone_config::remote_roles::ServerConfig::template(root)
                }
            };
            match validate(
                &template,
                path.parent().unwrap_or(Path::new("/")),
                root,
                role,
                &overrides,
                invocation,
            ) {
                Ok(()) => report.check(
                    "configuration",
                    "pass",
                    "configuration_defaults_valid",
                    format!(
                        "{} is absent; its generated defaults are valid; no generation is planned until the startup path and ownership checks pass",
                        path.display()
                    ),
                    0,
                ),
                Err(error) => invalid(report, error),
            }
            return true;
        }
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied
                && error.to_string().contains("symbolic link") =>
        {
            report.check(
                "configuration",
                "unknown",
                "inspection_document_link",
                format!(
                    "{} traverses a symbolic link; inspection will not read it",
                    path.display()
                ),
                28,
            );
            return false;
        }
        Err(error) => {
            report.io("configuration", error);
            return false;
        }
    };
    if before.file_type().is_symlink() {
        report.check(
            "configuration",
            "unknown",
            "inspection_document_link",
            format!(
                "{} is a symbolic link; inspection will not read it",
                path.display()
            ),
            28,
        );
        return false;
    }
    if !before.is_file() {
        report.check(
            "configuration",
            "refused",
            "invalid_config",
            format!("role document {} is not a regular file", path.display()),
            2,
        );
        return false;
    }
    let opened = match readonly::open_readonly(path) {
        Ok(opened) => opened,
        Err(error) => {
            report.io("configuration", error);
            return false;
        }
    };
    report.record_access(path, opened.atime_preserved);
    let mut file = opened.file;
    match file.metadata() {
        Ok(opened) if readonly::same(&before, &opened) => {}
        Ok(_) => {
            report.check(
                "configuration",
                "unknown",
                "inspection_changed",
                "role document changed during inspection",
                6,
            );
            return false;
        }
        Err(error) => {
            report.io("configuration", error);
            return false;
        }
    }
    let mut text = String::new();
    if let Err(error) = file.read_to_string(&mut text) {
        if error.kind() == io::ErrorKind::InvalidData {
            report.check(
                "configuration",
                "refused",
                "invalid_config",
                "role document is not valid UTF-8",
                2,
            );
        } else {
            report.io("configuration", error);
        }
        return false;
    }
    match readonly::metadata(path) {
        Ok(after) if readonly::same(&before, &after) => {}
        Ok(_) => {
            report.check(
                "configuration",
                "unknown",
                "inspection_changed",
                "role document changed during inspection",
                6,
            );
            return false;
        }
        Err(error) => {
            report.io("configuration", error);
            return false;
        }
    }
    match validate(
        &text,
        path.parent().unwrap_or(Path::new("/")),
        root,
        role,
        &overrides,
        invocation,
    ) {
        Ok(()) => report.check(
            "configuration",
            "pass",
            "configuration_valid",
            "role document and state-path settings are valid; engine execution was not checked",
            0,
        ),
        Err(error) => invalid(report, error),
    }
    false
}
