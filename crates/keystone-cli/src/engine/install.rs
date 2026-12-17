//! SPEC §15.3, ADR 0044: inert previews and authenticated durable install jobs.

use super::error;
use crate::output::StructuredError;
use keystone_config::engine_install::{self, HostFacts, Limits, Platform, PythonAvailable};
use keystone_config::install_settings::{self, InstallOverrides};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};

pub(super) async fn execute(
    command: &crate::grammar::Command,
    config: Option<&Path>,
    state_dir: &Path,
    env: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<Value, StructuredError> {
    use crate::grammar::Command;
    use reqwest::Method;
    use serde_json::json;
    match command {
        Command::EngineInstall {
            file,
            preview: true,
            host: None,
            confirm: None,
            yes: false,
            python_version,
            python_executable,
        } => {
            let spec = engine_install::load(file).map_err(install_error)?;
            // Owner rule 2026-09-25: a flag wins over its variable.
            let flags = InstallOverrides {
                python_version: python_version.clone(),
                python_executable: python_executable.clone(),
                tool_directories: None,
            };
            let host = host_facts(env, &flags)?;
            let operation = ulid::Ulid::new().to_string();
            let plan = engine_install::preview_for_operation(&spec, &host, &operation)
                .map_err(install_error)?;
            serde_json::to_value(plan).map_err(|e| error("internal", e.to_string()))
        }
        Command::EngineInstall {
            file,
            host,
            confirm,
            yes,
            ..
        } => {
            if *yes && confirm.is_none() {
                return Err(error(
                    "confirmation_required",
                    "--yes requires --confirm DIGEST",
                ));
            }
            let confirm = confirm.as_deref().map(validate_digest).transpose()?;
            let inputs = inputs(file)?;
            let api = crate::client::RoleClient::new(state_dir, config)?;
            let path = host_path(host.as_deref())?;
            if let Some(digest) = confirm {
                let name = serde_json::to_value(inputs.engine)
                    .map_err(|e| error("internal", e.to_string()))?;
                let name = name
                    .as_str()
                    .ok_or_else(|| error("internal", "invalid engine name"))?;
                confirm_name(name, *yes, true)?;
                // ADR 0044 §3: never re-preview here: the digest recovers the
                // immutable host-side snapshot and its original operation ID.
                let files: Vec<_> = inputs
                    .files
                    .iter()
                    .map(|(path, bytes)| json!({"path": path, "digest": sha256(bytes)}))
                    .collect();
                api.request(
                    Method::POST,
                    &path,
                    Some(json!({
                        "digest": digest, "confirm_name": name,
                        "spec_digest": sha256(&inputs.spec), "files": files,
                    })),
                )
                .await
            } else {
                let spec_digest = upload(&api, &path, &inputs.spec).await?;
                let mut files = Vec::with_capacity(inputs.files.len());
                for (name, bytes) in &inputs.files {
                    let digest = upload(&api, &path, bytes).await?;
                    files.push(json!({"path": name, "digest": digest}));
                }
                api.request(
                    Method::POST,
                    &format!("{path}/preview"),
                    Some(json!({"spec_digest": spec_digest, "files": files})),
                )
                .await
            }
        }
        Command::EngineInstallStatus { operation, host }
        | Command::EngineInstallCancel { operation, host } => {
            let api = crate::client::RoleClient::new(state_dir, config)?;
            let cancel = matches!(command, Command::EngineInstallCancel { .. });
            let host = segment(host.as_deref().unwrap_or("standalone"))?;
            let operation = segment(operation)?;
            let suffix = if cancel { "/cancel" } else { "" };
            api.request(
                if cancel { Method::POST } else { Method::GET },
                &format!("/operations/{operation}{suffix}?host={host}"),
                None,
            )
            .await
        }
        Command::EngineInstalls { host } => {
            let api = crate::client::RoleClient::new(state_dir, config)?;
            let path = host_path(host.as_deref())?;
            let mut installations = Vec::new();
            let mut cursor = None;
            let mut seen = std::collections::HashSet::new();
            loop {
                let query = match &cursor {
                    Some(cursor) => format!("?after_operation_id={cursor}&limit=128"),
                    None => "?limit=128".into(),
                };
                let mut page = api
                    .request(Method::GET, &format!("{path}{query}"), None)
                    .await?;
                let next = match page.get_mut("next_operation_id").map(Value::take) {
                    Some(Value::Null) => None,
                    Some(Value::String(next)) if !next.is_empty() => Some(next),
                    _ => return Err(error("internal", "Invalid installation list cursor")),
                };
                let rows = page
                    .get_mut("installations")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(|| error("internal", "Invalid installation list response"))?;
                // ADR 0044 §4 / T58: receipts are paginated summaries, but the
                // command must never silently print only the first page.
                if installations.len().saturating_add(rows.len()) > 8192 {
                    return Err(error("internal", "Installation list exceeds 8192 metadata entries; no partial result was printed"));
                }
                if next.is_some() && rows.is_empty() {
                    return Err(error(
                        "internal",
                        "Installation list cursor made no progress",
                    ));
                }
                installations.append(rows);
                match next {
                    Some(next) => {
                        cursor = Some(segment(&next)?);
                        if !seen.insert(next) {
                            return Err(error("internal", "Installation list repeated a cursor"));
                        }
                    }
                    None => {
                        page["installations"] = Value::Array(installations);
                        return Ok(page);
                    }
                }
            }
        }
        Command::EngineUninstall {
            installation,
            host,
            confirm,
            yes,
        } => {
            if *yes && confirm.is_none() {
                return Err(error(
                    "confirmation_required",
                    "--yes requires --confirm DIGEST",
                ));
            }
            // Allow the host's walks plus management's status and usage checks.
            let api = crate::client::RoleClient::with_timeout(
                state_dir,
                config,
                keystone_protocol::UNINSTALL_CONTROL_TIMEOUT + std::time::Duration::from_secs(90),
            )?;
            let path = format!(
                "{}/{}/uninstall",
                host_path(host.as_deref())?,
                segment(installation)?
            );
            if let Some(digest) = confirm {
                let digest = validate_digest(digest)?;
                confirm_name(installation, *yes, false)?;
                api.request(Method::POST, &path, Some(json!({
                    "operation_id": installation, "digest": digest, "confirm_name": installation,
                }))).await
            } else {
                api.request(Method::POST, &format!("{path}/preview"), Some(json!({})))
                    .await
            }
        }
        _ => Err(error("internal", "not an engine installation command")),
    }
}

fn segment(value: &str) -> Result<String, StructuredError> {
    if value.is_empty() || matches!(value, "." | "..") || value.chars().any(char::is_control) {
        return Err(error(
            "invalid_config",
            "host and operation identifiers must not be empty or contain controls",
        ));
    }
    // Encode a single path/query component, never allow host selectors to alter routes.
    use std::fmt::Write;
    let mut encoded = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(b));
        } else {
            write!(encoded, "%{b:02X}").expect("writing a String cannot fail");
        }
    }
    Ok(encoded)
}

fn host_path(host: Option<&str>) -> Result<String, StructuredError> {
    Ok(format!(
        "/hosts/{}/engine-installs",
        segment(host.unwrap_or("standalone"))?
    ))
}

fn validate_digest(digest: &str) -> Result<std::borrow::Cow<'_, str>, StructuredError> {
    engine_install::normalize_confirmation_digest(digest).ok_or_else(|| {
        error(
            "confirmation_required",
            "--confirm requires the complete sha256: lowercase digest from the preview",
        )
    })
}

fn confirm_name(name: &str, yes: bool, installation: bool) -> Result<(), StructuredError> {
    use std::io::{BufRead, IsTerminal};
    if yes {
        return Ok(());
    }
    // ADR 0044 §3: terminal confirmation is additional to the plan digest.
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        return Err(error(
            "not_interactive",
            "confirmation requires a terminal, or --yes with --confirm DIGEST",
        ));
    }
    let mut stderr = std::io::stderr();
    write_confirmation_prompt(&mut stderr, name, installation)
        .map_err(|e| error("not_interactive", e.to_string()))?;
    let mut answer = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut answer)
        .map_err(|e| error("not_interactive", e.to_string()))?;
    if answer.trim() != name {
        return Err(error(
            "declined",
            "confirmation did not match; nothing was started",
        ));
    }
    Ok(())
}

fn write_confirmation_prompt(
    output: &mut impl std::io::Write,
    name: &str,
    installation: bool,
) -> std::io::Result<()> {
    // ADR 0044 §3: consent names standard mode's full same-user authority.
    if installation {
        writeln!(output, "In standard mode, this description's build code runs as your host user with access to your files and Keystone's own role credentials. A virtual environment is not a sandbox. Confirm only code you trust.")?;
    }
    write!(output, "Type {name} to confirm the reviewed plan: ")?;
    output.flush()
}

struct Inputs {
    engine: engine_install::Engine,
    spec: Vec<u8>,
    files: Vec<(String, Vec<u8>)>,
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, StructuredError> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(16 * 1024 * 1024 + 1).read_to_end(&mut bytes))
        .map_err(|e| error("invalid_engine_install", e.to_string()))?;
    if bytes.len() > 16 * 1024 * 1024 {
        return Err(error(
            "invalid_engine_install",
            "installation input exceeds 16 MiB",
        ));
    }
    Ok(bytes)
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    encode_hex(&Sha256::digest(bytes))
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(encoded, "{b:02x}").expect("writing a String cannot fail");
    }
    encoded
}

fn inputs(file: &Path) -> Result<Inputs, StructuredError> {
    let verified = engine_install::load(file).map_err(install_error)?;
    let spec = read_bounded(file)?;
    let parsed = engine_install::parse(
        std::str::from_utf8(&spec).map_err(|e| error("invalid_engine_install", e.to_string()))?,
    )
    .map_err(install_error)?;
    if serde_json::to_value(&parsed).map_err(|e| error("internal", e.to_string()))?
        != serde_json::to_value(&verified.document).map_err(|e| error("internal", e.to_string()))?
    {
        return Err(error(
            "invalid_engine_install",
            "spec changed while reading; preview again",
        ));
    }
    let mut files: Vec<_> = verified
        .patches
        .into_iter()
        .map(|p| (p.declaration.path, p.bytes))
        .collect();
    if let Some(lock) = &verified.document.lock {
        let bytes = read_bounded(&file.parent().unwrap_or(Path::new(".")).join(&lock.path))?;
        if sha256(&bytes) != lock.sha256 {
            return Err(error(
                "invalid_engine_install",
                "lock changed while reading; preview again",
            ));
        }
        files.push((lock.path.clone(), bytes));
    }
    Ok(Inputs {
        engine: verified.document.engine,
        spec,
        files,
    })
}

async fn upload(
    api: &crate::client::RoleClient,
    path: &str,
    bytes: &[u8],
) -> Result<String, StructuredError> {
    use serde_json::json;
    let digest = sha256(bytes);
    // ADR 0044 §4: transfers are content-addressed and bounded, not large manifests.
    for (index, chunk) in bytes.chunks(16 * 1024).enumerate() {
        let offset = index * 16 * 1024;
        let hex = encode_hex(chunk);
        api.request(
            reqwest::Method::POST,
            &format!("{path}/inputs"),
            Some(json!({
                "action": "upload", "digest": digest, "offset": offset,
                "hex": hex, "complete": offset + chunk.len() == bytes.len(),
            })),
        )
        .await?;
    }
    Ok(digest)
}

fn install_error(refusal: engine_install::InstallError) -> StructuredError {
    error("invalid_engine_install", refusal.to_string())
}

fn root_error(message: impl Into<String>) -> StructuredError {
    error("install_root_unavailable", message)
}

fn host_facts(
    env: &dyn Fn(&str) -> Option<String>,
    flags: &InstallOverrides,
) -> Result<HostFacts, StructuredError> {
    // SPEC §15.3, ADR 0044: use the executing user's home, never a system root.
    let home = env("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| root_error("HOME is required for user-local engine installation"))?;
    if !home.is_absolute() || home.parent().is_none() {
        return Err(root_error("HOME must be an absolute user home directory"));
    }
    let home = home
        .canonicalize()
        .map_err(|e| root_error(format!("cannot inspect HOME: {e}")))?;
    if !home.is_dir() || home.parent().is_none() {
        return Err(root_error("HOME must resolve to a user home directory"));
    }
    let data = env("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let install_root = directory_destination(&data.join("keystone/engine-installs"))?;
    if !install_root.starts_with(&home) {
        return Err(root_error(
            "XDG_DATA_HOME/keystone/engine-installs must remain under HOME",
        ));
    }

    // ADR 0044: exact interpreter identity is an explicit operator fact. In
    // particular, PATH discovery and `python --version` are not preview actions.
    let settings = install_settings::resolve(&Value::Null, flags, &InstallOverrides::from_env(env))
        .map_err(|e| error("internal", e.detail))?;
    let python = match (settings.python_version, settings.python_executable) {
        (Some(version), Some(executable)) => {
            if !executable.is_absolute() {
                return Err(error(
                    "python_unavailable",
                    "--python-executable or KEYSTONE_INSTALL_PYTHON_EXECUTABLE must be an absolute interpreter path; preview never probes Python",
                ));
            }
            Some(PythonAvailable {
                version,
                executable,
            })
        }
        (None, None) => None,
        _ => {
            return Err(error(
                "python_unavailable",
                "supply both --python-version and --python-executable, or KEYSTONE_INSTALL_PYTHON_VERSION and KEYSTONE_INSTALL_PYTHON_EXECUTABLE, as exact local facts; preview never probes Python",
            ));
        }
    };
    Ok(HostFacts {
        platform: Platform {
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        },
        python,
        // ADR 0044: conservative local caps, not an enforced memory guarantee.
        policy: Limits {
            memory: 12 * 1024 * 1024 * 1024,
            swap: 0,
            cpus: 2,
            timeout: 3600,
            disk: 30 * 1024 * 1024 * 1024,
            processes: 256,
        },
        // No delegated cgroup or strict sandbox has been established here.
        cgroup_available: false,
        strict_sandbox_available: false,
        install_root,
        home,
        tool_directories: Vec::new(),
        allowed_mirror_origins: Vec::new(),
    })
}

/// Resolve existing ancestors without creating a destination. Canonicalizing
/// the nearest existing directory also refuses an XDG symlink escaping HOME.
fn directory_destination(path: &Path) -> Result<PathBuf, StructuredError> {
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return Err(root_error("XDG_DATA_HOME must be absolute without '..'"));
    }
    let mut ancestor = path;
    let mut missing = Vec::new();
    loop {
        match std::fs::symlink_metadata(ancestor) {
            Ok(_) => {
                let mut resolved = ancestor
                    .canonicalize()
                    .map_err(|e| root_error(format!("cannot resolve installation root: {e}")))?;
                if !resolved.is_dir() {
                    return Err(root_error("installation root ancestor is not a directory"));
                }
                for name in missing.into_iter().rev() {
                    resolved.push(name);
                }
                return Ok(resolved);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                missing.push(ancestor.file_name().ok_or_else(|| {
                    root_error("installation root has no existing directory ancestor")
                })?);
                ancestor = ancestor.parent().ok_or_else(|| {
                    root_error("installation root has no existing directory ancestor")
                })?;
            }
            Err(e) => return Err(root_error(format!("cannot inspect installation root: {e}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // T56: exercise the actual prompt writer, not a duplicate warning fixture.
    #[test]
    fn installation_confirmation_names_files_and_role_credentials() {
        let mut output = Vec::new();
        write_confirmation_prompt(&mut output, "vllm", true).unwrap();
        let prompt = String::from_utf8(output).unwrap();
        assert!(prompt.contains("build code runs as your host user"));
        assert!(prompt.contains("your files"));
        assert!(prompt.contains("Keystone's own role credentials"));
        assert!(prompt.contains("not a sandbox"));
        assert!(prompt.ends_with("Type vllm to confirm the reviewed plan: "));
        let mut removal = Vec::new();
        write_confirmation_prompt(&mut removal, "install-a", false).unwrap();
        assert_eq!(removal, b"Type install-a to confirm the reviewed plan: ");
    }

    // T56: facts are explicit, conservative and do not create the destination.
    #[test]
    fn local_facts_are_read_only_and_have_conservative_caps() {
        let dir = tempfile::tempdir().unwrap();
        let facts = host_facts(
            &|key| match key {
                "HOME" => Some(dir.path().to_string_lossy().into_owned()),
                "KEYSTONE_INSTALL_PYTHON_VERSION" => Some("3.12.12".into()),
                "KEYSTONE_INSTALL_PYTHON_EXECUTABLE" => Some("/home/me/bin/python".into()),
                _ => None,
            },
            &InstallOverrides::default(),
        )
        .unwrap();
        assert_eq!(facts.platform.os, std::env::consts::OS);
        assert_eq!(facts.platform.arch, std::env::consts::ARCH);
        assert_eq!(facts.policy.memory, 12 * 1024 * 1024 * 1024);
        assert_eq!(facts.policy.swap, 0);
        assert_eq!(facts.policy.cpus, 2);
        assert_eq!(facts.policy.timeout, 3600);
        assert_eq!(facts.policy.disk, 30 * 1024 * 1024 * 1024);
        assert_eq!(facts.policy.processes, 256);
        assert!(!facts.cgroup_available);
        assert!(!facts.strict_sandbox_available);
        assert_eq!(
            facts.install_root,
            dir.path()
                .canonicalize()
                .unwrap()
                .join(".local/share/keystone/engine-installs")
        );
        let python = facts.python.unwrap();
        assert_eq!(python.version, "3.12.12");
        assert_eq!(python.executable, Path::new("/home/me/bin/python"));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    // T56: an explicitly selected data root under HOME is honored, not created.
    #[test]
    fn local_xdg_destination_is_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let facts = host_facts(
            &|key| match key {
                "HOME" => Some(dir.path().to_string_lossy().into_owned()),
                "XDG_DATA_HOME" => Some(data.to_string_lossy().into_owned()),
                _ => None,
            },
            &InstallOverrides::default(),
        )
        .unwrap();
        assert_eq!(
            facts.install_root,
            dir.path()
                .canonicalize()
                .unwrap()
                .join("data/keystone/engine-installs")
        );
        assert!(facts.python.is_none());
        assert!(!data.exists());
    }

    // T56: a service account without a suitable home cannot select another root.
    #[test]
    fn unavailable_home_and_relative_interpreter_are_refused() {
        assert_eq!(
            host_facts(&|_| None, &InstallOverrides::default())
                .err()
                .unwrap()
                .code,
            "install_root_unavailable"
        );
        let dir = tempfile::tempdir().unwrap();
        let err = host_facts(
            &|key| match key {
                "HOME" => Some(dir.path().to_string_lossy().into_owned()),
                "KEYSTONE_INSTALL_PYTHON_VERSION" => Some("3.12.12".into()),
                "KEYSTONE_INSTALL_PYTHON_EXECUTABLE" => Some("python".into()),
                _ => None,
            },
            &InstallOverrides::default(),
        )
        .err()
        .unwrap();
        assert_eq!(err.code, "python_unavailable");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
