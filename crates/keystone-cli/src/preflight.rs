//! Issue #360: a bounded, CLI-local snapshot, never a startup reservation.
//! ADR 0017: no protocol, migration, lock or durable-session format changes.
mod configuration;
mod ownership;
mod readonly;

use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use keystone_controller::ownership::{
    missing_state_directories_with, validate_database_metadata, validate_directory_metadata,
    validate_directory_name,
};
use keystone_launchers::{
    database_permission_repair, directory_permission_repair, permission_repair_directories,
    validate_controller_lock_metadata, validate_controller_lock_path_with,
};
use keystone_store::migrations;
use serde_json::{json, Value};

use crate::grammar::PreflightRole;

const UNAVAILABLE: u8 = crate::output::ExitCode::PREFLIGHT_UNAVAILABLE.0 as u8;

struct Report {
    value: Value,
    exit: u8,
    inspection_failed: bool,
}

impl Report {
    fn check(&mut self, name: &str, result: &str, code: &str, detail: impl Into<String>, exit: u8) {
        let detail = detail.into();
        if exit == 13 && result == "unknown" {
            self.inspection_failed = true;
        }
        if exit != 0
            && self.value["refusals"].as_array().is_some_and(|refusals| {
                refusals.iter().any(|refusal| {
                    refusal["code"] == code
                        && refusal["detail"] == detail
                        && refusal["exit"] == exit
                })
            })
        {
            return;
        }
        self.value["checks"]
            .as_array_mut()
            .expect("report array")
            .push(json!({
                "name": name, "result": result, "code": code, "detail": detail,
            }));
        if exit != 0 {
            self.value["refusals"]
                .as_array_mut()
                .expect("report array")
                .push(json!({
                    "check": name, "code": code, "detail": detail, "exit": exit,
                }));
            if rank(exit) > rank(self.exit) {
                self.exit = exit;
            }
        }
    }
    fn io(&mut self, name: &str, error: io::Error) {
        let kind = error.kind();
        let failure = readonly::Failure::io(error);
        if kind == io::ErrorKind::NotADirectory || failure.detail.starts_with("unsafe controller ")
        {
            self.value["path"]["safe"] = json!(false);
            self.check(name, "refused", "invalid_config", failure.detail, 2);
        } else if kind == io::ErrorKind::PermissionDenied {
            self.check(
                name,
                "unknown",
                "inspection_inaccessible",
                failure.detail,
                28,
            );
        } else {
            self.check(name, "unknown", failure.code, failure.detail, failure.exit);
        }
    }

    fn record_access(&mut self, path: &Path, atime_preserved: bool) {
        if atime_preserved {
            return;
        }
        self.value["access"]["atime_preserved"] = json!(false);
        let paths = self.value["access"]["atime_may_have_changed"]
            .as_array_mut()
            .expect("access paths");
        let reported_path = json!(path.to_string_lossy());
        if !paths.contains(&reported_path) {
            paths.push(reported_path);
            self.check(
                "access",
                "pass",
                "inspection_atime_may_change",
                format!("{}: read-only access could update atime because the process does not own this file; contents and other metadata were not modified", path.display()),
                0,
            );
        }
    }

    fn finish(mut self) -> (Value, u8) {
        self.value["schema_version"] = json!(1);
        self.value["verdict"] = json!(match self.exit {
            0 => "accepted",
            6 => "retry",
            UNAVAILABLE => "unavailable",
            13 if self.inspection_failed => "failed",
            _ => "refused",
        });
        self.value["code"] = if self.exit == UNAVAILABLE {
            json!("preflight_unavailable")
        } else {
            self.value["refusals"]
                .as_array()
                .and_then(|refusals| refusals.iter().find(|refusal| refusal["exit"] == self.exit))
                .map_or(Value::Null, |refusal| refusal["code"].clone())
        };
        (self.value, self.exit)
    }
}

fn startup_refusal(
    report: &mut Report,
    check: &str,
    path: &Path,
    error: crate::output::StructuredError,
) {
    let exit = error.exit_code().0 as u8;
    report.check(
        check,
        "refused",
        error.code,
        format!("{}: {}", path.display(), error.message),
        exit,
    );
}

fn startup_io(
    report: &mut Report,
    check: &str,
    path: &Path,
    error: io::Error,
    standalone: bool,
    preparing_new_state: bool,
) {
    if error.kind() == io::ErrorKind::Unsupported {
        report.io(check, error);
        return;
    }
    let cause = error.to_string();
    let error = keystone_controller::OwnedStateError::Ownership(error);
    let mut error: crate::output::StructuredError = if standalone {
        crate::roles::startup_ownership_error(error, preparing_new_state).into()
    } else {
        crate::remote_roles::owned_state_refused(error)
    };
    if !error.message.contains(&cause) {
        error.message.push_str(": ");
        error.message.push_str(&cause);
    }
    if cause.starts_with("unsafe controller ") {
        let exit = error.exit_code().0 as u8;
        report.check(check, "refused", error.code, cause, exit);
    } else {
        startup_refusal(report, check, path, error);
    }
}

fn rank(exit: u8) -> u8 {
    match exit {
        13 => 5,
        5 => 4,
        2 => 3,
        6 => 2,
        UNAVAILABLE => 1,
        _ => 0,
    }
}

fn exists(report: &mut Report, check: &str, path: &Path) -> Option<bool> {
    match readonly::metadata(path) {
        Ok(_) => Some(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(false),
        Err(error) => {
            report.io(check, error);
            None
        }
    }
}

// Refuse intermediate symbolic links before resolving any suffix.
fn no_symlink_chain(path: &Path) -> io::Result<bool> {
    for component in path.ancestors() {
        match readonly::metadata(component) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Ok(false),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

struct PathPlan<'a> {
    missing: Vec<&'a Path>,
    repairs: Vec<(&'a Path, u32, u32)>,
}

fn check_paths<'a>(
    state: &'a Path,
    store_paths: &[&'a Path; 4],
    lock: &Path,
    standalone: bool,
    repairable_root: Option<&Path>,
) -> io::Result<PathPlan<'a>> {
    let uid = nix::unistd::geteuid().as_raw();
    validate_directory_name(state)?;
    validate_controller_lock_path_with(lock, repairable_root, &readonly::metadata)?;
    let missing = missing_state_directories_with(state, &readonly::metadata)?;
    if let Some(parent) = missing.first().and_then(|directory| directory.parent()) {
        readonly::directory_creation_access(parent)?;
    }
    let mut repairs = Vec::new();
    if let Some(root) = repairable_root {
        for directory in permission_repair_directories(state, root) {
            match readonly::metadata(directory) {
                Ok(metadata) => {
                    if let Some(required) = directory_permission_repair(directory, &metadata, uid)?
                    {
                        repairs.push((directory, metadata.mode() & 0o7777, required));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    match readonly::metadata(state) {
        Ok(metadata) => {
            let mode = repairs
                .iter()
                .find(|(path, _, _)| *path == state)
                .map_or(metadata.mode() & 0o7777, |(_, _, required)| *required);
            validate_directory_metadata(state, uid, &metadata, mode)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match readonly::metadata(lock) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        Ok(metadata) if metadata.is_dir() => {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
        Ok(metadata) => validate_controller_lock_metadata(lock, &metadata, uid)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if standalone {
        for &path in store_paths {
            match readonly::metadata(path) {
                Ok(metadata) => {
                    if let Some(required) = database_permission_repair(&metadata, uid) {
                        repairs.push((path, metadata.mode() & 0o7777, required));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(PathPlan { missing, repairs })
}

fn registrations(report: &mut Report, root: &Path, role: PreflightRole, named: Option<&Path>) {
    use keystone_config::registration::{
        config_home, custom_engines_beside, engines_path, legacy_engines_path,
    };
    use std::os::unix::fs::MetadataExt;
    fn presence(report: &mut Report, path: &Path, required: bool) -> Option<bool> {
        match readonly::metadata(path) {
            Ok(metadata) if metadata.is_file() && metadata.nlink() == 1 => Some(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Some(false),
            _ if !required => None,
            _ => {
                report.check("registrations", "unknown", "registration_presence_unknown",
                    format!("{} cannot be inspected as an unambiguous regular registration file without following links", path.display()), 28);
                None
            }
        }
    }
    let current = engines_path(root);
    let legacy = legacy_engines_path(
        named,
        config_home(&|key| std::env::var(key).ok().filter(|s| !s.is_empty())).as_deref(),
    );
    let mut files = Vec::new();
    let mut complete = true;
    for custom in [false, true] {
        let path = if custom {
            custom_engines_beside(&current)
        } else {
            current.clone()
        };
        let old = legacy.as_ref().map(|path| {
            if custom {
                custom_engines_beside(path)
            } else {
                path.clone()
            }
        });
        let relevant = role == PreflightRole::Standalone;
        let present = presence(report, &path, relevant);
        let old_present = old
            .as_ref()
            .and_then(|path| presence(report, path, relevant && present != Some(true)));
        let would_copy = match (present, old_present) {
            _ if !relevant => Some(false),
            (Some(true), _) => Some(false),
            (None, _) => None,
            (_, None) if old.is_some() => None,
            (_, Some(false)) => Some(false),
            (Some(false), Some(true)) => Some(old.as_ref() != Some(&path)),
            (Some(false), None) if old.is_none() => Some(false),
            _ => None,
        };
        complete &= would_copy.is_some();
        files.push(json!({"path":path.to_string_lossy(),"exists":present,
            "legacy_path":old.as_ref().map(|path| path.to_string_lossy()),
            "legacy_exists":old_present,"would_copy":would_copy}));
    }
    report.value["registrations"] = Value::Array(files);
    if complete {
        report.check("registrations", "pass", "registration_presence_only",
            "reported current and legacy registration presence and would-copy decisions; no registration content was read or copied", 0);
    }
}

enum PathSignature {
    Present(std::fs::Metadata),
    Missing,
    Unavailable(io::ErrorKind, Option<i32>),
}

impl PathSignature {
    fn capture(report: &mut Report, path: &Path) -> Self {
        match readonly::metadata(path) {
            Ok(metadata) => Self::Present(metadata),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::Missing,
            Err(error) => {
                let signature = Self::Unavailable(error.kind(), error.raw_os_error());
                report.io("store", error);
                signature
            }
        }
    }

    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Present(before), Self::Present(after)) => readonly::same(before, after),
            (Self::Missing, Self::Missing) => true,
            (Self::Unavailable(kind, code), Self::Unavailable(other_kind, other_code)) => {
                kind == other_kind && code == other_code
            }
            _ => false,
        }
    }

    fn same_directory(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Present(before), Self::Present(after)) if before.is_dir() && after.is_dir() => {
                before.dev() == after.dev()
                    && before.ino() == after.ino()
                    && before.mode() == after.mode()
                    && before.uid() == after.uid()
                    && before.gid() == after.gid()
            }
            _ => self.same(other),
        }
    }

    fn available(&self) -> bool {
        !matches!(self, Self::Unavailable(..))
    }

    fn nonempty(&self) -> bool {
        matches!(self, Self::Present(metadata) if metadata.len() != 0)
    }
}

fn needs_recovery(signatures: &[PathSignature; 4]) -> bool {
    signatures[1].nonempty() || signatures[3].nonempty()
}

fn record_ownership(report: &mut Report, observation: ownership::Observation) {
    report.value["ownership"] = observation.value;
    if let Some((code, detail)) = observation.refusal {
        let result = if report.value["ownership"]["state"] == "unknown" {
            "unknown"
        } else {
            "refused"
        };
        report.check("ownership", result, code, detail, observation.exit);
    } else {
        report.check(
            "ownership",
            "pass",
            "ownership_observed_unheld",
            "no kernel-held flock was observed for this path/inode; no ownership was acquired",
            0,
        );
    }
}

fn store(
    report: &mut Report,
    state: &Path,
    paths: &[&Path; 4],
    lock: &Path,
    standalone: bool,
) -> bool {
    let owner_before = ownership::observe(lock);
    let before = paths.map(|path| PathSignature::capture(report, path));
    // Retain every ancestor's identity, including missing directories. A
    // missing store is not a definite prediction if its parent changes.
    let directories: Vec<_> = state
        .ancestors()
        .map(|path| (path, PathSignature::capture(report, path)))
        .collect();
    let present = match &before[0] {
        PathSignature::Present(_) => Some(true),
        PathSignature::Missing => Some(false),
        PathSignature::Unavailable(..) => None,
    };
    report.value["store"]["exists"] = json!(present);
    let available = before.iter().all(PathSignature::available)
        && directories
            .iter()
            .all(|(_, signature)| signature.available());
    let read = (|| {
        if !available || !owner_before.observed_unheld() {
            return None;
        }
        let uid = nix::unistd::geteuid().as_raw();
        for (index, (path, signature)) in paths.iter().zip(&before).enumerate() {
            let PathSignature::Present(metadata) = signature else {
                continue;
            };
            if standalone && index == 0 && metadata.is_dir() {
                report.value["store"]["compatibility"] = json!("refused");
                report.check(
                    "store",
                    "refused",
                    "internal",
                    format!(
                        "{} is a directory, not a SQLite store; startup would fail to open it",
                        path.display()
                    ),
                    13,
                );
                return None;
            }
            let mode = if standalone {
                database_permission_repair(metadata, uid).unwrap_or(metadata.mode() & 0o7777)
            } else {
                metadata.mode() & 0o7777
            };
            if let Err(error) = validate_database_metadata(path, uid, metadata, mode) {
                report.value["path"]["safe"] = json!(false);
                startup_io(report, "store", path, error, standalone, false);
                return None;
            }
        }
        match no_symlink_chain(paths[0]) {
            Ok(true) => {}
            Ok(false) => {
                report.check(
                    "store",
                    "unknown",
                    "inspection_unavailable",
                    "store path traverses a symbolic link; no database was opened",
                    28,
                );
                return None;
            }
            Err(error) => {
                report.io("store", error);
                return None;
            }
        }
        if !available
            || !owner_before.observed_unheld()
            || needs_recovery(&before)
            || present != Some(true)
        {
            return None;
        }
        if paths[0].to_str().is_none() {
            report.check(
                "store",
                "unknown",
                "inspection_unavailable",
                "SQLite inspection requires a valid UTF-8 source path",
                28,
            );
            return None;
        }
        let PathSignature::Present(expected) = &before[0] else {
            return None;
        };
        Some(readonly::inspect(paths[0], expected))
    })();
    let after = paths.map(|path| PathSignature::capture(report, path));
    let mut changed = before.iter().zip(&after).any(|(a, b)| !a.same(b));
    for (path, signature) in directories {
        changed |= !signature.same_directory(&PathSignature::capture(report, path));
    }
    let owner_after = ownership::observe(lock);
    // Preserve real inspection failures (including exit-13 I/O precedence),
    // but never publish schema metadata until all observations agree.
    let read = read.and_then(|result| match result {
        Ok(inspection) => {
            report.record_access(paths[0], inspection.atime_preserved);
            Some(inspection.metadata)
        }
        Err(mut failure) => {
            report.record_access(paths[0], failure.atime_preserved);
            changed |= failure.code == "inspection_changed";
            if let Some(error) = failure.store_error.take() {
                report.value["store"]["compatibility"] = json!("refused");
                let detail = error.to_string();
                let mut error: crate::output::StructuredError = if standalone {
                    crate::roles::StartError::Store(error).into()
                } else {
                    crate::remote_roles::owned_state_refused(
                        keystone_controller::OwnedStateError::Store(error),
                    )
                };
                if !error.message.contains(&detail) {
                    error.message.push_str(": ");
                    error.message.push_str(&detail);
                }
                startup_refusal(report, "store", paths[0], error);
            } else {
                report.check(
                    "store",
                    "unknown",
                    failure.code,
                    failure.detail,
                    failure.exit,
                );
            }
            None
        }
    });
    let ownership_known = owner_before.observed_unheld() && owner_after.observed_unheld();
    let ownership_changed = !owner_before.same_evidence(&owner_after);
    let not_quiescent = changed || ownership_changed || owner_before.held() || owner_after.held();
    if ownership_changed {
        let evidence = json!({
            "state": "unknown",
            "observations": [owner_before.value, owner_after.value],
        });
        if owner_before.refusal.is_some() {
            record_ownership(report, owner_before);
        }
        if owner_after.refusal.is_some() {
            record_ownership(report, owner_after);
        }
        report.value["ownership"] = evidence;
        report.check(
            "ownership",
            "unknown",
            "ownership_changed",
            "controller ownership evidence changed during inspection",
            6,
        );
    } else {
        record_ownership(report, owner_after);
    }
    if not_quiescent {
        report.value["store"]["compatibility"] = json!("unknown");
        let retry_exit = if changed
            && !report.value["refusals"]
                .as_array()
                .expect("refusals")
                .iter()
                .any(|refusal| refusal["exit"] == 6)
        {
            6
        } else {
            0
        };
        report.check(
            "store",
            "unknown",
            "inspection_not_quiescent",
            "a role appears to be running or the store was not closed cleanly",
            retry_exit,
        );
        return false;
    }
    if needs_recovery(&before) || needs_recovery(&after) {
        report.value["store"]["compatibility"] = json!("unknown");
        report.check(
            "store",
            "unknown",
            "inspection_requires_recovery",
            "the store has a non-empty WAL or rollback journal; a role appears to be running or the store was not closed cleanly; normal startup must recover it before immutable inspection",
            28,
        );
        return false;
    }
    if !ownership_known {
        report.check(
            "store",
            "unknown",
            "inspection_unavailable",
            "complete observed-unheld ownership could not be established; no database was opened",
            0,
        );
        return false;
    }
    if !available {
        return false;
    }
    if present == Some(false) {
        report.value["store"]["compatibility"] = json!("new");
        report.value["store"]["lineage"] = json!("not_applicable");
        report.value["store"]["pending_migrations"] = json!(migrations::latest_version());
        report.check("store", "pass", "store_new", "store is absent; startup would create it and apply all migrations; inspection created nothing", 0);
        return true;
    }
    let Some(metadata) = read else {
        return true;
    };
    report.value["store"]["stamp"] = json!(metadata.stamp);
    report.value["store"]["read_basis"] = json!("immutable_main");
    report.value["store"]["lineage"] = json!(if metadata.stamp < 59 {
        "not_applicable"
    } else if metadata.stamp > migrations::latest_version() {
        "unknown"
    } else if metadata.incompatible_lineage.is_none() {
        "released"
    } else {
        "incompatible"
    });
    match migrations::check_compatibility(metadata) {
        Ok(()) => {
            let pending = migrations::latest_version() - metadata.stamp.max(0);
            let migration_word = if pending == 1 {
                "migration"
            } else {
                "migrations"
            };
            report.value["store"]["pending_migrations"] = json!(pending);
            report.value["store"]["compatibility"] = json!(if pending == 0 {
                "compatible"
            } else {
                "upgrade_needed"
            });
            report.check("store", "pass", if pending == 0 { "store_compatible" } else { "store_upgrade_needed" },
                if pending == 0 { format!("schema {} is compatible", metadata.stamp) }
                else { format!("upgrade needed but compatible: would migrate from {} to {} ({pending} {migration_word})", metadata.stamp, migrations::latest_version()) }, 0);
        }
        Err(error) => {
            report.value["store"]["compatibility"] = json!("refused");
            report.check(
                "store",
                "refused",
                "store_from_newer_version",
                error.to_string(),
                5,
            );
        }
    }
    true
}

/// The command returns its report even on ordinary refusals (ADR 0021).
/// Held/changing observations take precedence over unavailable evidence.
pub fn execute(
    root: &Path,
    role: PreflightRole,
    config: Option<&Path>,
    invocation: &crate::grammar::Invocation,
) -> (Value, u8) {
    let name = match role {
        PreflightRole::Standalone => "standalone",
        PreflightRole::Server => "server",
    };
    let state = if role == PreflightRole::Standalone {
        root.join("server")
    } else {
        root.to_path_buf()
    };
    let store_path = state.join("srv.sqlite3");
    let sidecars = ["-wal", "-shm", "-journal"].map(|suffix| {
        let mut path = store_path.as_os_str().to_owned();
        path.push(suffix);
        PathBuf::from(path)
    });
    let store_paths = [
        store_path.as_path(),
        sidecars[0].as_path(),
        sidecars[1].as_path(),
        sidecars[2].as_path(),
    ];
    let lock = state.join("controller.lock");
    let named = crate::engine::named_role_document(config, &|key| {
        std::env::var(key).ok().filter(|s| !s.is_empty())
    });
    let mut report = Report {
        value: json!({
            "binary":{"version":env!("CARGO_PKG_VERSION"),"store_min":0,"store_max":migrations::latest_version()},
            "state_dir":root.to_string_lossy(),"role":name,
            "access":{"atime_preserved":true,"atime_may_have_changed":[]},
            "store":{"path":store_path.to_string_lossy(),"exists":null,"stamp":null,"lineage":"unknown",
                "compatibility":"unknown","pending_migrations":null,"read_basis":"unavailable"},
            "path":{"safe":null,"would_need_creation":[],"would_repair_permissions":[]},"ownership":{"state":"unknown"},
            "registrations":[],"checks":[],"refusals":[],
            "limitations":[
                "This is a snapshot, not a reservation: startup must recheck paths, compatibility and ownership.",
                "A clean result is not authorization to start models or execute/import engine code.",
                "This does not predict migration success, free disk space, credentials/decryption, host_name_changed, runtime or engine correctness, hardware/inventory readiness, profile acceptance or admission.",
                "Kernel locks are advisory; other programs may ignore them, and a reported PID is diagnostic only.",
                "Only a stable, observed-unheld store with absent or empty WAL and rollback journal is inspected; its main database is authoritative at the instant of the check.",
                "No state contents, permissions, ownership, modification times, temporary files, sessions, registrations, secrets or runtime helpers are created or modified; a separately reported non-owner read-only fallback may update access time. No hosts, probes or engine imports are invoked."
            ]
        }),
        exit: 0,
        inspection_failed: false,
    };
    let standalone = role == PreflightRole::Standalone;
    // Use the most permissive real repair boundary until configuration tells
    // whether startup may repair ROOT or only ROOT/server. Structural and
    // protected-ancestor refusals do not depend on that later distinction.
    let normalized_root = state.parent().unwrap_or(root);
    let preliminary = validate_directory_name(&state).and_then(|()| {
        validate_controller_lock_path_with(
            &lock,
            standalone.then_some(normalized_root),
            &readonly::metadata,
        )
    });
    if let Err(error) = preliminary {
        report.io("state_path", error);
        return report.finish();
    }
    let needs_generation =
        configuration::check(&mut report, root, role, named.as_deref(), invocation);
    if report.exit != 0 {
        return report.finish();
    }
    let first_credentials = standalone
        && named.is_some()
        && exists(&mut report, "store_path", &store_path) == Some(false)
        && exists(
            &mut report,
            "credentials_path",
            &crate::roles::credentials_path(root),
        ) == Some(false);
    let repairable_root = if standalone {
        Some(if needs_generation || first_credentials {
            normalized_root
        } else {
            state.as_path()
        })
    } else {
        None
    };
    if !standalone && needs_generation {
        if let Ok(metadata) = readonly::metadata(&state) {
            if let Err(error) = crate::remote_roles::validate_private_directory(&metadata) {
                report.value["path"]["safe"] = json!(false);
                startup_refusal(&mut report, "state_path", &state, error);
                return report.finish();
            }
        }
    }
    if !standalone {
        let identity = state.join("identity");
        let missing = readonly::metadata(&identity)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
        if !needs_generation || !missing {
            if let Err(failure) = keystone_agent::identity_storage::validate_directory_with(
                &identity,
                nix::unistd::geteuid().as_raw(),
                &readonly::metadata,
                &no_symlink_chain,
            ) {
                report.value["path"]["safe"] = json!(false);
                let error = crate::remote_roles::identity_refused_with(
                    "Server identity",
                    &identity,
                    &failure,
                    "; run init server first",
                    &readonly::metadata,
                );
                startup_refusal(&mut report, "identity", &identity, error);
                return report.finish();
            }
        }
    }
    let plan = match check_paths(&state, &store_paths, &lock, standalone, repairable_root) {
        Ok(plan) => plan,
        Err(error) => {
            report.value["path"]["safe"] = json!(false);
            startup_io(
                &mut report,
                "state_path",
                &state,
                error,
                standalone,
                needs_generation || first_credentials,
            );
            return report.finish();
        }
    };
    report.value["path"]["safe"] = json!(true);
    report.check("path", "pass", "safe_state_path",
        "state paths satisfy the same access, creation and permission decisions startup uses; nothing was changed", 0);
    let stable = store(&mut report, &state, &store_paths, &lock, standalone);
    if stable
        && report.value["ownership"]["state"] == "observed_unheld"
        && !matches!(report.exit, 6 | 28)
    {
        report.value["path"]["would_need_creation"] = json!(plan.missing);
        report.value["path"]["would_repair_permissions"] = json!(plan.repairs.into_iter().map(|(path, current, required)| json!({
            "path": path, "current_mode": format!("{current:04o}"), "required_mode": format!("{required:04o}"),
        })).collect::<Vec<_>>());
        if needs_generation {
            report.check("configuration", "pass", "configuration_would_generate",
                "startup would generate the missing implicit role document after taking ownership; inspection generated nothing", 0);
        }
    }
    if report.exit == 0 {
        registrations(&mut report, root, role, named.as_deref());
    }
    report.finish()
}

/// Text is projected from exactly the same report as JSON (ADR 0021).
pub fn render(value: &Value) -> String {
    let mut text = crate::detail::record(
        &format!(
            "State preflight: {} (snapshot only)",
            value["verdict"].as_str().unwrap_or("unavailable")
        ),
        &json!({
            "binary_version":value["binary"]["version"],"store_min":value["binary"]["store_min"],"store_max":value["binary"]["store_max"],
            "verdict":value["verdict"],"code":value["code"],"schema_version":value["schema_version"],
            "state_dir":value["state_dir"],"role":value["role"],"store":value["store"],
            "path":value["path"],"ownership":value["ownership"],"registrations":value["registrations"],"access":value["access"],
        }),
    );
    if let Some(checks) = value["checks"].as_array() {
        for check in checks {
            text.push_str(&format!(
                "{} [{}]: {}\n",
                check["result"].as_str().unwrap_or("unknown"),
                check["code"].as_str().unwrap_or("unknown"),
                check["detail"].as_str().unwrap_or("unknown")
            ));
        }
    }
    if let Some(limitations) = value["limitations"].as_array() {
        for limitation in limitations {
            text.push_str(&format!(
                "Note: {}\n",
                limitation.as_str().unwrap_or("unknown")
            ));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    // T03 T33 T37: all normal refusals remain in JSON; an unexpected I/O
    // failure wins even when compatibility/path/ownership also refuse.
    #[test]
    fn refusal_precedence_is_not_numeric_order() {
        let mut report = Report {
            value: json!({"checks":[],"refusals":[]}),
            exit: 0,
            inspection_failed: false,
        };
        for (index, (exit, expected)) in
            [(28, 28), (6, 6), (2, 2), (5, 5), (13, 13), (5, 13), (2, 13)]
                .into_iter()
                .enumerate()
        {
            report.check(
                "test",
                "refused",
                "named_refusal",
                format!("observable detail {index}"),
                exit,
            );
            assert_eq!(report.exit, expected);
        }
        assert_eq!(report.value["checks"].as_array().unwrap().len(), 7);
        assert_eq!(report.value["refusals"].as_array().unwrap().len(), 7);
    }

    #[test]
    fn repeated_observation_reports_one_refusal_per_cause() {
        let mut report = Report {
            value: json!({"checks":[],"refusals":[]}),
            exit: 0,
            inspection_failed: false,
        };
        for check in ["state", "database", "wal"] {
            report.check(
                check,
                "refused",
                "invalid_config",
                "/state/link: symbolic link",
                2,
            );
        }
        assert_eq!(report.value["refusals"].as_array().unwrap().len(), 1);
        let (value, exit) = report.finish();
        assert_eq!(exit, 2);
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["verdict"], "refused");
    }

    // T03 T33: an inspection fault is not a prediction that startup refuses.
    #[test]
    fn internal_inspection_failure_is_distinct_from_predicted_store_failure() {
        for predicted in [true, false] {
            let mut report = Report {
                value: json!({"checks":[],"refusals":[]}),
                exit: 0,
                inspection_failed: false,
            };
            if predicted {
                report.check("store", "refused", "internal", "startup would fail", 13);
            } else {
                report.io("store", io::Error::other("inspection read failed"));
            }
            let (value, exit) = report.finish();
            assert_eq!(exit, 13);
            assert_eq!(
                value["verdict"],
                if predicted { "refused" } else { "failed" }
            );
            assert_eq!(value["code"], "internal");
            assert!(render(&value).starts_with(&format!(
                "State preflight: {} (snapshot only)",
                value["verdict"].as_str().unwrap()
            )));
        }
    }

    // T03 T37: the summary uses the documented code without losing its cause.
    #[test]
    fn unavailable_report_emits_its_exit_code_and_specific_cause() {
        let mut report = Report {
            value: json!({"checks":[],"refusals":[]}),
            exit: 0,
            inspection_failed: false,
        };
        report.check(
            "store",
            "unknown",
            "inspection_requires_recovery",
            "nonempty WAL",
            28,
        );
        let (value, exit) = report.finish();
        assert_eq!(exit, 28);
        assert_eq!(value["verdict"], "unavailable");
        assert_eq!(value["code"], "preflight_unavailable");
        assert_eq!(value["refusals"][0]["code"], "inspection_requires_recovery");
        assert!(render(&value).contains("preflight_unavailable"));
    }

    // T03 T33: absence and inaccessible evidence are distinct; a changed
    // errno cannot silently reuse a previous inspection.
    #[test]
    fn path_signatures_compare_absence_and_inaccessible_evidence() {
        let absent = PathSignature::Missing;
        assert!(absent.same(&PathSignature::Missing));
        let denied =
            PathSignature::Unavailable(io::ErrorKind::PermissionDenied, Some(libc::EACCES));
        assert!(!absent.same(&denied));
        assert!(denied.same(&PathSignature::Unavailable(
            io::ErrorKind::PermissionDenied,
            Some(libc::EACCES),
        )));
        assert!(!denied.same(&PathSignature::Unavailable(
            io::ErrorKind::PermissionDenied,
            Some(libc::EPERM),
        )));
        assert!(!needs_recovery(&std::array::from_fn(|_| {
            PathSignature::Missing
        })));
    }

    // T03 T33 T37: sibling activity is not a change of directory custody.
    #[test]
    fn directory_custody_ignores_access_and_sibling_timestamps_but_not_modes() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let before = PathSignature::Present(readonly::metadata(directory.path()).unwrap());
        std::fs::write(directory.path().join("unrelated"), b"unrelated").unwrap();
        std::fs::File::open(directory.path())
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_accessed(std::time::UNIX_EPOCH))
            .unwrap();
        let after = PathSignature::Present(readonly::metadata(directory.path()).unwrap());
        assert!(before.same_directory(&after));
        assert!(!before.same(&after));
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o770)).unwrap();
        let unsafe_mode = PathSignature::Present(readonly::metadata(directory.path()).unwrap());
        assert!(!before.same_directory(&unsafe_mode));
    }
}
