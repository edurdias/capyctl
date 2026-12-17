//! T58 / ADR 0044: tiny offline archives, never real engine qualification.
use super::*;
use crate::engine_install::{InputProvider, LocalInputs};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

const OBSERVATION: ResourceObservation = ResourceObservation {
    memory_total: 64 << 30,
    memory_available: 64 << 30,
    disk_available: 64 << 30,
};

struct Fixture {
    _home: tempfile::TempDir,
    target: Target,
    host: HostFacts,
    inputs: LocalInputs,
    plan: Value,
}
impl Fixture {
    async fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let target = Target {
            role_document: home.path().join("host.yaml"),
            kind: host_admin::RoleKind::Standalone,
            engines: home.path().join("engines.yaml"),
            state_dir: home.path().join("state"),
            socket: home.path().join("role.sock"),
        };
        let mut host = host_facts(
            &|key| (key == "HOME").then(|| home.path().to_string_lossy().into_owned()),
            &InstallSettings::default(),
        )
        .unwrap();
        host.strict_sandbox_available = false;
        // Match the real worker's execution measurement without Python or package
        // imports. The artifact below is an inert three-byte POSIX tar payload.
        host = Worker::new(host, Arc::new(LocalInputs::default()), 0, 0)
            .with_observation(OBSERVATION)
            .host_facts()
            .await
            .unwrap();
        let archive = archive();
        let archive_path = home.path().join("fixture.tar");
        std::fs::write(&archive_path, &archive).unwrap();
        let origin = "https://example.invalid/tiny-offline.tar";
        let mut inputs = LocalInputs::default();
        inputs.artifacts.insert(origin.into(), archive_path);
        let document = json!({
            "schema_version":1,"kind":"engine_install","engine":"tensorfold",
            "platform":host.platform,
            "archive":{"url":origin,"bytes":archive.len(),"sha256":crate::engine_install::digest(&archive)},
            "build":{"backend":"native_archive","limits":{"memory":"64MiB","swap":"0GiB","cpus":1,"timeout":"5s","disk":"16MiB","processes":32}}
        });
        let bytes = serde_json::to_vec(&document).unwrap();
        let hash = crate::engine_install::digest(&bytes);
        let dir = state(&target).unwrap();
        upload(&dir, &hash, 0, &hex::encode(&bytes), true).unwrap();
        let plan = preview(&target, &dir, "host-a", host.clone(), hash, Vec::new()).unwrap();
        Self {
            _home: home,
            target,
            host,
            inputs,
            plan,
        }
    }
    fn operation(&self) -> &str {
        self.plan["operation_id"].as_str().unwrap()
    }
    fn digest(&self) -> &str {
        self.plan["digest"].as_str().unwrap()
    }
    fn inputs(&self) -> LocalInputs {
        LocalInputs {
            artifacts: self.inputs.artifacts.clone(),
            source_bundles: self.inputs.source_bundles.clone(),
        }
    }
    fn worker(&self) -> Worker {
        Worker::new(self.host.clone(), Arc::new(self.inputs()), 0, 0).with_observation(OBSERVATION)
    }
    async fn status(&self) -> Value {
        handle(
            &self.target,
            "host-a",
            self.host.clone(),
            Request::Status {
                operation_id: self.operation().into(),
            },
            None,
            Some(OBSERVATION),
        )
        .await
        .unwrap()
    }
    async fn terminal(&self) -> Value {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let value = self.status().await;
                if !["planned", "downloading", "building"]
                    .contains(&value["state"].as_str().unwrap())
                {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }
}
fn archive() -> Vec<u8> {
    let mut header = [0u8; 512];
    header[..12].copy_from_slice(b"bin/fixture\0");
    header[100..108].copy_from_slice(b"0000700\0");
    header[124..136].copy_from_slice(b"00000000003\0");
    header[148..156].fill(b' ');
    header[156] = b'0';
    let checksum: u64 = header.iter().map(|&byte| u64::from(byte)).sum();
    header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
    let mut bytes = header.to_vec();
    bytes.extend_from_slice(b"ok\n");
    bytes.resize(2048, 0);
    bytes
}

/// A genuine successful service continuation, shared with registration tests.
pub(crate) async fn completed_fixture() -> (Target, HostFacts, String, tempfile::TempDir) {
    let fixture = Fixture::new().await;
    start(
        &fixture.target,
        &state(&fixture.target).unwrap(),
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
    let completion = snapshot_path(&fixture.target, fixture.operation()).join("completion.json");
    assert!(
        completion.is_file(),
        "Installed must follow durable completion publication"
    );
    let operation = fixture.operation().to_owned();
    (fixture.target, fixture.host, operation, fixture._home)
}

// T58 / ADR 0044 §§4–5: crash between role publication and the terminal
// journal reconciles the receipt, but cannot create or replace role evidence.
#[tokio::test]
async fn completion_precedes_terminal_journal_and_survives_reconciliation_gap() {
    let fixture = Fixture::new().await;
    let saved = load_preview(
        &fixture.target,
        &state(&fixture.target).unwrap(),
        "host-a",
        Some(fixture.operation()),
        None,
    )
    .unwrap();
    let verified = verified_snapshot(&fixture.target, &saved).unwrap();
    let target = fixture.target.clone();
    let preview = saved.clone();
    let (job, evidence) = fixture
        .worker()
        .install_publishing(
            fixture.operation(),
            &verified,
            &saved.plan.digest,
            Cancellation::default(),
            move |job, evidence| {
                let directory = Directory::open(&job.directory)?;
                let recorded = super::super::read_job(&directory)?;
                assert_ne!(recorded.state, State::Installed);
                assert!(recorded.charged);
                assert!(directory
                    .open_file(Path::new("receipt.complete.json"))
                    .is_ok());
                publish_completion(
                    &target,
                    &preview,
                    job,
                    &evidence.receipt_sha256,
                    &evidence.output_manifest_sha256,
                )
            },
        )
        .await
        .unwrap();
    assert_eq!(job.state, State::Installed);
    assert!(evidence.is_some());
    let completion = snapshot_path(&fixture.target, fixture.operation()).join("completion.json");
    let bytes = std::fs::read(&completion).unwrap();
    let directory = Directory::open(&job.directory).unwrap();
    let mut gap = job;
    gap.state = State::Building;
    gap.charged = true;
    super::super::persist(&directory, &gap).unwrap();
    let status = fixture.status().await;
    assert_eq!(status["state"], "installed");
    assert_eq!(status["registration_available"], true);
    assert!(status.get("registration_command").is_some());
    assert_eq!(std::fs::read(&completion).unwrap(), bytes);
    std::fs::write(&completion, b"{}").unwrap();
    let status = fixture.status().await;
    assert_eq!(status["state"], "installed");
    assert_eq!(status["registration_available"], false);
    assert_eq!(
        status["registration_unavailable_reason"],
        "completion_record_unavailable"
    );
    assert!(status.get("registration_command").is_none());
    assert_eq!(std::fs::read(&completion).unwrap(), b"{}");
}

// T58 / SPEC §4.2 / ADR 0044 §§4–5: publication failure never becomes
// Installed, and proven-ended failed work does not strand its resource charge.
#[tokio::test]
async fn completion_write_failure_never_becomes_silently_installed() {
    let fixture = Fixture::new().await;
    let completion = snapshot_path(&fixture.target, fixture.operation()).join("completion.json");
    std::fs::create_dir(&completion).unwrap();
    start(
        &fixture.target,
        &state(&fixture.target).unwrap(),
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    let mut status = fixture.terminal().await;
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while status["charged"] == true {
        assert_ne!(status["state"], "installed");
        assert!(std::time::Instant::now() < deadline, "{status}");
        tokio::time::sleep(Duration::from_millis(10)).await;
        status = fixture.status().await;
    }
    assert_eq!(status["state"], "failed");
    assert_eq!(status["error"], "completion_record_unavailable");
    assert_eq!(status["charged"], false);
    assert!(status.get("registration_command").is_none());
    assert_eq!(fixture.status().await["state"], "failed");
    assert!(completion.is_dir());
}

// T58 / ADR 0044 §5: interruption reaches the actual retained-output
// traversal, not just a check before taking the registration lock.
#[tokio::test]
async fn registration_output_hash_observes_deadline_and_cancellation() {
    let (target, host, operation, _home) = completed_fixture().await;
    let snapshot = Directory::open(&snapshot_path(&target, &operation)).unwrap();
    let completion: Completion = serde_json::from_slice(
        &snapshot
            .read(Path::new("completion.json"), 16 << 10)
            .unwrap(),
    )
    .unwrap();
    for reason in [
        "registration_verification_timeout",
        "registration_verification_cancelled",
    ] {
        let checks = AtomicUsize::new(0);
        let error = verify_registration(
            &target,
            &host.install_root,
            &completion.identity,
            &completion.identity.directory.join("prefix"),
            &|| {
                if checks.fetch_add(1, Ordering::Relaxed) >= 2 {
                    Err(std::io::Error::other(reason))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().ends_with(reason));
        assert!(checks.load(Ordering::Relaxed) >= 3);
    }
}

#[tokio::test] // T58
async fn inert_preview_retains_operation_inputs_and_resolves_by_host_bound_digest() {
    let fixture = Fixture::new().await;
    assert!(!fixture.host.install_root.exists());
    assert!(!fixture.target.engines.exists());
    assert!(!fixture.target.role_document.exists());
    let dir = state(&fixture.target).unwrap();
    let resolved = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Resolve {
            digest: Some(fixture.digest().into()),
            operation_id: None,
            spec_digest: None,
            files: None,
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert_eq!(resolved["digest"], fixture.plan["digest"]);
    assert_eq!(resolved["operation_id"], fixture.plan["operation_id"]);
    assert_eq!(resolved["host"], fixture.plan["host"]);
    assert!(resolved["input_disk_bytes"].as_u64().unwrap() > 0);
    assert!(load_preview(
        &fixture.target,
        &dir,
        "host-b",
        None,
        Some(fixture.digest())
    )
    .is_err());
    let stored = load_preview(
        &fixture.target,
        &dir,
        "host-a",
        None,
        Some(fixture.digest()),
    )
    .unwrap();
    assert_eq!(stored.operation_id, fixture.operation());
    let bare = fixture.digest().strip_prefix("sha256:").unwrap();
    assert_eq!(
        load_preview(&fixture.target, &dir, "host-a", None, Some(bare))
            .unwrap()
            .operation_id,
        fixture.operation()
    );
    for (digest, reason) in [
        ("short".to_owned(), "confirmation_required"),
        (format!("sha256:{}", "0".repeat(64)), "confirmation_stale"),
    ] {
        assert_eq!(
            load_preview(&fixture.target, &dir, "host-a", None, Some(&digest))
                .err()
                .unwrap()
                .to_string(),
            reason
        );
    }
    assert_eq!(
        stored.plan.destination,
        fixture.host.install_root.join(fixture.operation())
    );
    assert!(fixture.plan.get("registration_command").is_none());
}

#[test] // T58
fn uploads_are_bounded_verified_resumable_and_no_follow() {
    let home = tempfile::tempdir().unwrap();
    let target = Target {
        role_document: home.path().join("role"),
        kind: host_admin::RoleKind::Host,
        engines: home.path().join("engines"),
        state_dir: home.path().join("state"),
        socket: home.path().join("socket"),
    };
    let dir = state(&target).unwrap();
    let bytes = vec![b'a'; MAX_CHUNK + 3];
    let hash = crate::engine_install::digest(&bytes);
    assert_eq!(
        upload(&dir, &hash, 0, &hex::encode(&bytes[..MAX_CHUNK]), false).unwrap()["offset"],
        MAX_CHUNK
    );
    upload(&dir, &hash, 0, &hex::encode(&bytes[..MAX_CHUNK]), false).unwrap();
    upload(
        &dir,
        &hash,
        MAX_CHUNK as u64,
        &hex::encode(&bytes[MAX_CHUNK..]),
        true,
    )
    .unwrap();
    assert_eq!(blob(&dir, &hash).unwrap(), bytes);
    assert!(upload(&dir, &"0".repeat(64), 0, "01", true).is_err());
    assert!(upload(&dir, "../escape", 0, "", true).is_err());
    assert!(upload(&dir, &hash, 0, &"00".repeat(MAX_CHUNK + 1), false).is_err());
    assert!(upload(&dir, &hash, MAX_BLOB + 1, "", false).is_err());
    let canary = home.path().join("canary");
    std::fs::write(&canary, b"untouched").unwrap();
    let malicious = "f".repeat(64);
    std::os::unix::fs::symlink(
        &canary,
        target
            .state_dir
            .join("engine-install-service/uploads")
            .join(&malicious),
    )
    .unwrap();
    assert!(upload(&dir, &malicious, 0, "00", true).is_err());
    assert_eq!(std::fs::read(canary).unwrap(), b"untouched");
}

#[tokio::test] // T58
async fn changed_facts_or_retained_bytes_refuse_before_admission() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    let mut worker = fixture.worker();
    worker.host.policy.timeout = 1;
    let error = start(
        &fixture.target,
        &dir,
        "host-a",
        worker,
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "confirmation_stale");
    assert!(!fixture.host.install_root.exists());
    let snapshot =
        Directory::open(&snapshot_path(&fixture.target, fixture.operation()).join("inputs"))
            .unwrap();
    snapshot
        .write(Path::new("engine.yaml"), b"changed")
        .unwrap();
    let error = start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "confirmation_stale");
    assert!(!fixture.host.install_root.exists());
}

struct GatedInputs {
    local: LocalInputs,
    calls: Arc<AtomicUsize>,
    release: Arc<Notify>,
}
#[async_trait::async_trait]
impl InputProvider for GatedInputs {
    async fn artifact(
        &self,
        origin: &str,
        destination: &Path,
        limit: u64,
    ) -> crate::engine_install::Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.release.notified().await;
        self.local.artifact(origin, destination, limit).await
    }
}
fn gated(fixture: &Fixture) -> (Worker, Arc<AtomicUsize>, Arc<Notify>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let inputs = GatedInputs {
        local: fixture.inputs(),
        calls: calls.clone(),
        release: release.clone(),
    };
    (
        Worker::new(fixture.host.clone(), Arc::new(inputs), 0, 0).with_observation(OBSERVATION),
        calls,
        release,
    )
}
async fn entered(calls: &AtomicUsize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test] // T58
async fn admission_returns_before_artifact_and_reconnect_never_duplicates_or_registers() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    let (worker, calls, release) = gated(&fixture);
    let initial = tokio::time::timeout(
        Duration::from_secs(2),
        start(
            &fixture.target,
            &dir,
            "host-a",
            worker.clone(),
            None,
            fixture.digest(),
            "tensorfold",
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(["planned", "downloading"].contains(&initial["state"].as_str().unwrap()));
    assert!(initial.get("registration_command").is_none());
    entered(&calls).await;
    let mut reconnect = worker;
    reconnect.host.policy.timeout = 1;
    let again = start(
        &fixture.target,
        &dir,
        "host-a",
        reconnect,
        Some(fixture.operation()),
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(initial["operation_id"], again["operation_id"]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    release.notify_one();
    let done = fixture.terminal().await;
    assert_eq!(done["state"], "installed", "{done}");
    assert_eq!(done["registration_available"], true);
    let instructions = done["registration_instructions"].as_str().unwrap();
    for required in [
        "role's UID",
        "HOME",
        "XDG_DATA_HOME",
        "state directory",
        "role configuration",
        "bare sudo",
    ] {
        assert!(instructions.contains(required), "{required}");
    }
    assert!(done["registration_command"]
        .as_str()
        .unwrap()
        .contains("keystone engine add"));
    let registration_name = done["registration_name"].as_str().unwrap();
    assert_eq!(
        registration_name,
        format!("engine-{}", fixture.operation().to_ascii_lowercase())
    );
    assert!(keystone_config::registration::valid_profile_name(
        registration_name
    ));
    assert!(done["registration_command"]
        .as_str()
        .unwrap()
        .ends_with(&format!(" --name {registration_name}")));
    assert_eq!(done["registration_command_scope"], "installation_host");
    assert_eq!(done["approvals_required"]["granted"], false);
    assert!(done["approvals_required"]["status"]
        .as_str()
        .unwrap()
        .contains("unknown until a deployment is selected"));
    let flags: Vec<_> = done["approvals_required"]["guidance"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["flag"].as_str().unwrap())
        .collect();
    assert_eq!(
        flags,
        [
            "--approve-option",
            "--approve-path",
            "--approve-env",
            "--allow-remote-code"
        ]
    );
    assert_eq!(done["receipt"]["result"], "installed");
    assert_eq!(done["receipt"]["summary"], true);
    assert!(done["receipt"].get("manifest").is_none());
    assert!(done["receipt"].get("installed_packages").is_none());
    assert!(done["receipt"]["manifest_entry_count"].as_u64().unwrap() > 0);
    assert!(done["receipt"].get("complete_receipt_path").is_none());
    for field in [
        "home",
        "directory",
        "owner",
        "process",
        "scope",
        "spawn_pending",
        "boot",
    ] {
        assert!(done.get(field).is_none(), "{field}");
    }
    assert_eq!(
        std::fs::read(
            fixture
                .host
                .install_root
                .join(fixture.operation())
                .join("prefix/bin/fixture")
        )
        .unwrap(),
        b"ok\n"
    );
    assert!(!fixture.target.engines.exists());
    assert!(!fixture.target.role_document.exists());
    let listed = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::List {
            after_operation_id: None,
            limit: None,
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert_eq!(
        listed["installations"][0]["operation_id"],
        fixture.operation()
    );
    assert!(listed["installations"][0]
        .get("registration_command")
        .is_some());
    // Receipt loss must remove the handoff, not silently trust installed state.
    std::fs::remove_file(
        fixture
            .host
            .install_root
            .join(fixture.operation())
            .join("receipt.complete.json"),
    )
    .unwrap();
    let uncertain = fixture.status().await;
    assert_eq!(uncertain["state"], "outcome_unknown");
    let free_usage = Usage::default();
    assert!(uncertain.get("registration_command").is_none());
    assert_eq!(uncertain["charged"], true);
    assert_eq!(uncertain["error"], "invalid_install_receipt");
    let uninstall = || {
        handle(
            &fixture.target,
            "host-a",
            fixture.host.clone(),
            Request::UninstallPreview {
                operation_id: fixture.operation().into(),
            },
            Some(&free_usage),
            Some(OBSERVATION),
        )
    };
    assert_eq!(
        admin_error(uninstall().await.unwrap_err()).code,
        "invalid_install_receipt"
    );
    let installation = fixture.host.install_root.join(fixture.operation());
    std::fs::remove_file(installation.join("job.json")).unwrap();
    let uncertain = fixture.status().await;
    assert_eq!(uncertain["state"], "outcome_unknown");
    assert_eq!(uncertain["charged"], true);
    assert_eq!(uncertain["error"], "installation_record_unknown");
    assert_eq!(
        admin_error(uninstall().await.unwrap_err()).code,
        "uninstall_preflight_failed"
    );
    assert!(installation.exists());
}

#[tokio::test] // T58
async fn durable_cancel_reaps_download_owner_and_never_exposes_handoff() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    let (worker, calls, _release) = gated(&fixture);
    start(
        &fixture.target,
        &dir,
        "host-a",
        worker.clone(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    entered(&calls).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let cancelled = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Cancel {
            operation_id: fixture.operation().into(),
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["charged"], false);
    assert!(cancelled.get("registration_command").is_none());
    let reconnect = start(
        &fixture.target,
        &dir,
        "host-a",
        worker,
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(reconnect["state"], "cancelled");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!fixture.target.engines.exists());
}

#[tokio::test] // T58
async fn uninstall_never_accepts_usage_from_the_request_body() {
    let fixture = Fixture::new().await;
    let missing = execute_observed(
        &fixture.target,
        "host-a",
        json!({"action":"uninstall_preview","operation_id":fixture.operation()}),
        None,
        Some(OBSERVATION),
        &InstallSettings::default(),
    )
    .await
    .unwrap_err();
    assert_eq!(missing.code, "usage_unavailable");
    let forged = execute_observed(&fixture.target, "host-a", json!({"action":"uninstall_preview","operation_id":fixture.operation(),"usage":{"registered_profiles":[]}}), None, Some(OBSERVATION), &InstallSettings::default()).await.unwrap_err();
    assert_eq!(forged.code, "invalid_engine_install");
    let dir = state(&fixture.target).unwrap();
    start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
    let usage = Usage {
        registered_profiles: vec!["retired-profile".into()],
        ..Usage::default()
    };
    assert!(handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::UninstallPreview {
            operation_id: fixture.operation().into()
        },
        Some(&usage),
        Some(OBSERVATION)
    )
    .await
    .is_err());
    assert!(fixture.host.install_root.join(fixture.operation()).exists());
    let free = Usage::default();
    let plan = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::UninstallPreview {
            operation_id: fixture.operation().into(),
        },
        Some(&free),
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    let request = Request::Uninstall {
        operation_id: fixture.operation().into(),
        digest: plan["digest"].as_str().unwrap().into(),
        confirm_name: fixture.operation().into(),
    };
    handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        request,
        Some(&free),
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert!(!fixture.host.install_root.join(fixture.operation()).exists());
    let error = start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "operation_not_found");
    let status = fixture.status().await;
    assert_eq!(status["state"], "uninstalled");
    assert_eq!(status["charged"], false);
    assert_eq!(status["disk_bytes"], 0);
    assert!(!fixture.target.engines.exists());
}

/// The settings a role started with `env` alone resolves.
fn environment_only(env: &dyn Fn(&str) -> Option<String>) -> InstallSettings {
    use keystone_config::install_settings::{resolve, InstallOverrides};
    let none = InstallOverrides::default();
    resolve(&Value::Null, &none, &InstallOverrides::from_env(env)).unwrap()
}

#[test] // T58
fn capacity_and_explicit_host_facts_are_read_only() {
    let home = tempfile::tempdir().unwrap();
    let env = |key: &str| match key {
        "HOME" => Some(home.path().to_string_lossy().into_owned()),
        "KEYSTONE_INSTALL_PYTHON_VERSION" => Some("3.12.12".into()),
        "KEYSTONE_INSTALL_PYTHON_EXECUTABLE" => Some(
            home.path()
                .join("never-executed")
                .to_string_lossy()
                .into_owned(),
        ),
        _ => None,
    };
    let host = host_facts(&env, &environment_only(&env)).unwrap();
    assert_eq!(host.python.as_ref().unwrap().version, "3.12.12");
    assert!(!host.install_root.exists());
    let sample = capacity(&host, Some(OBSERVATION)).unwrap();
    assert!(sample["memory_total"].as_u64().unwrap() > 0);
    assert!(sample["memory_available"].as_u64().unwrap() > 0);
    assert!(sample["disk_available"].as_u64().unwrap() > 0);
    assert!(sample["sampled_at_ms"].as_i64().unwrap() > 0);
    assert!(!host.install_root.exists());
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}

#[test] // T03 T58: a job uses the settings the role resolved, not its environment.
fn host_facts_use_the_resolved_installation_settings() {
    let home = tempfile::tempdir().unwrap();
    let env = |key: &str| match key {
        "HOME" => Some(home.path().to_string_lossy().into_owned()),
        "KEYSTONE_INSTALL_PYTHON_VERSION" => Some("3.9.9".into()),
        "KEYSTONE_INSTALL_PYTHON_EXECUTABLE" => Some("/environment/python".into()),
        "KEYSTONE_INSTALL_TOOL_DIRECTORIES" => Some("/environment/bin".into()),
        _ => None,
    };
    let resolved = InstallSettings {
        python_version: Some("3.12.13".into()),
        python_executable: Some("/resolved/python3.12".into()),
        tool_directories: vec!["/resolved/bin".into(), "/usr/bin".into()],
    };
    let host = host_facts(&env, &resolved).unwrap();
    let python = host.python.unwrap();
    assert_eq!(python.version, "3.12.13");
    assert_eq!(python.executable, Path::new("/resolved/python3.12"));
    assert_eq!(
        host.tool_directories,
        [Path::new("/resolved/bin"), Path::new("/usr/bin")]
    );
    let unset = host_facts(&env, &InstallSettings::default()).unwrap();
    assert!(unset.python.is_none());
    assert!(unset.tool_directories.is_empty());
}

#[test] // T03 T58: a role configured by variables alone sees what it saw before.
fn an_environment_only_role_keeps_its_installation_facts() {
    let home = tempfile::tempdir().unwrap();
    let tools = std::cell::Cell::new("/opt/toolchain/bin:/usr/bin");
    let env = |key: &str| match key {
        "HOME" => Some(home.path().to_string_lossy().into_owned()),
        "KEYSTONE_INSTALL_PYTHON_VERSION" => Some("3.12.12".into()),
        "KEYSTONE_INSTALL_PYTHON_EXECUTABLE" => Some("/home/me/bin/python3.12".into()),
        "KEYSTONE_INSTALL_TOOL_DIRECTORIES" => Some(tools.get().into()),
        _ => None,
    };
    let host = host_facts(&env, &environment_only(&env)).unwrap();
    let python = host.python.unwrap();
    assert_eq!(python.version, "3.12.12");
    assert_eq!(python.executable, Path::new("/home/me/bin/python3.12"));
    assert_eq!(
        host.tool_directories,
        [Path::new("/opt/toolchain/bin"), Path::new("/usr/bin")]
    );
    // An empty list is unset: the default directories, not a refusal.
    tools.set("");
    let host = host_facts(&env, &environment_only(&env)).unwrap();
    assert!(host.tool_directories.is_empty());
    spec::validate_tool_directories(&host, 0, Mode::Standard).unwrap();
}

#[test] // T58: a wrong value refuses the request with the code it always had.
fn a_wrong_installation_setting_refuses_the_request() {
    let home = tempfile::tempdir().unwrap();
    let env = |key: &str| (key == "HOME").then(|| home.path().to_string_lossy().into_owned());
    for (version, executable) in [
        (Some("3.12.13"), None),
        (None, Some("/usr/bin/python3.12")),
        (Some("3.12.13"), Some("python3.12")),
    ] {
        let settings = InstallSettings {
            python_version: version.map(str::to_owned),
            python_executable: executable.map(PathBuf::from),
            tool_directories: Vec::new(),
        };
        let error = host_facts(&env, &settings).unwrap_err();
        assert_eq!(
            error.code, "python_unavailable",
            "{version:?} {executable:?}"
        );
    }
    // A bad tool directory is carried to the plan, which refuses it.
    let settings = InstallSettings {
        tool_directories: vec!["relative/bin".into()],
        ..Default::default()
    };
    let host = host_facts(&env, &settings).unwrap();
    assert!(spec::validate_tool_directories(&host, 0, Mode::Standard).is_err());
}

#[tokio::test] // T57/T58
async fn cli_current_input_refs_and_typed_name_are_checked_before_admission() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    let no_headroom = Some(ResourceObservation {
        memory_available: 0,
        disk_available: 0,
        ..OBSERVATION
    });
    let error = start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "wrong-name",
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "confirmation_required");
    let error = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Start {
            operation_id: None,
            digest: fixture.digest().into(),
            confirm_name: "tensorfold".into(),
            spec_digest: Some("0".repeat(64)),
            files: Some(Vec::new()),
        },
        None,
        no_headroom,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "confirmation_stale");
    let error = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Resolve {
            operation_id: None,
            digest: Some(fixture.digest().into()),
            spec_digest: Some("0".repeat(64)),
            files: None,
        },
        None,
        no_headroom,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "confirmation_stale");
    let saved = load_preview(
        &fixture.target,
        &dir,
        "host-a",
        None,
        Some(fixture.digest()),
    )
    .unwrap();
    let error = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Start {
            operation_id: None,
            digest: fixture.digest().into(),
            confirm_name: "tensorfold".into(),
            spec_digest: Some(saved.spec_digest),
            files: Some(vec![FileRef {
                path: "extra.patch".into(),
                digest: "0".repeat(64),
            }]),
        },
        None,
        no_headroom,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "confirmation_stale");
    assert!(!fixture.host.install_root.exists());
}

#[tokio::test] // T58
async fn aggregate_staging_limit_refuses_without_pruning_confirmed_inputs() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    // A sparse file exercises logical/allocated accounting without consuming
    // hundreds of megabytes or depending on filesystem free space.
    let sparse = dir
        .create_new_file(Path::new("uploads/quota-fixture"))
        .unwrap();
    sparse.set_len(MAX_STAGING_BYTES).unwrap();
    let hash = crate::engine_install::digest(b"new");
    let error = upload(&dir, &hash, 0, &hex::encode(b"new"), true).unwrap_err();
    assert_eq!(error.to_string(), "input_staging_full");
    assert!(blob(&dir, &hash).is_err());
    assert!(staging_budget(&dir, 0, MAX_STAGING_ENTRIES).is_err());
    let saved = load_preview(
        &fixture.target,
        &dir,
        "host-a",
        None,
        Some(fixture.digest()),
    )
    .unwrap();
    assert!(verified_snapshot(&fixture.target, &saved).is_ok());
    assert!(!fixture.host.install_root.exists());
}

#[tokio::test] // T58
async fn large_results_are_immutable_verified_bounded_chunk_snapshots() {
    let fixture = Fixture::new().await;
    let small = json!({"small":true});
    assert_eq!(
        result_envelope(&fixture.target, small).unwrap(),
        json!({"small":true})
    );
    let value = json!({"payload":"x".repeat(INLINE_RESULT_BYTES + 1)});
    let expected = serde_json::to_vec(&value).unwrap();
    let reference = result_envelope(&fixture.target, value).unwrap();
    let digest = reference["result_digest"].as_str().unwrap();
    assert_eq!(reference["result_bytes"], expected.len());
    let mut bytes = Vec::with_capacity(expected.len());
    let mut offset = 0;
    loop {
        let chunk = handle(
            &fixture.target,
            "host-a",
            fixture.host.clone(),
            Request::ReadResult {
                digest: digest.into(),
                offset,
            },
            None,
            Some(OBSERVATION),
        )
        .await
        .unwrap();
        assert_eq!(chunk["offset"], offset);
        assert_eq!(chunk["total"], expected.len());
        let hex = chunk["hex"].as_str().unwrap();
        assert!(hex.len() <= MAX_CHUNK * 2);
        assert!(serde_json::to_vec(&chunk).unwrap().len() < INLINE_RESULT_BYTES);
        bytes.extend(hex::decode(hex).unwrap());
        offset = chunk["next_offset"].as_u64().unwrap();
        if chunk["complete"] == true {
            break;
        }
    }
    assert_eq!(bytes, expected);
    assert_eq!(crate::engine_install::digest(&bytes), digest);
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(result_envelope(&fixture.target, value).unwrap(), reference);
    let dir = state(&fixture.target).unwrap();
    assert!(read_result(&dir, digest, bytes.len() as u64 + 1).is_err());
    let at_end = read_result(&dir, digest, bytes.len() as u64).unwrap();
    assert_eq!(at_end["hex"], "");
    assert_eq!(at_end["complete"], true);
    dir.write(&PathBuf::from(format!("results/{digest}")), b"changed")
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        result_envelope(&fixture.target, value)
            .unwrap_err()
            .to_string(),
        "result_digest_mismatch"
    );
    let canary = fixture._home.path().join("result-canary");
    std::fs::write(&canary, b"untouched").unwrap();
    let symlink_digest = "f".repeat(64);
    std::os::unix::fs::symlink(
        &canary,
        fixture
            .target
            .state_dir
            .join("engine-install-service/results")
            .join(&symlink_digest),
    )
    .unwrap();
    assert!(read_result(&dir, &symlink_digest, 0).is_err());
    assert_eq!(std::fs::read(canary).unwrap(), b"untouched");
}

#[tokio::test] // T58
async fn oversized_or_over_quota_results_refuse_without_unbounded_publication() {
    let fixture = Fixture::new().await;
    let error = result_envelope(
        &fixture.target,
        json!({"payload":"x".repeat(MAX_BLOB as usize)}),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "result_limit");
    let dir = state(&fixture.target).unwrap();
    let sparse = dir
        .create_new_file(Path::new("results/quota-fixture"))
        .unwrap();
    sparse.set_len(MAX_STAGING_BYTES).unwrap();
    let error = result_envelope(
        &fixture.target,
        json!({"payload":"x".repeat(INLINE_RESULT_BYTES)}),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "input_staging_full");
    assert!(!fixture.host.install_root.exists());
}

#[tokio::test] // T58
async fn installation_list_pages_ids_before_loading_receipt_summaries() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    let initial = load_preview(
        &fixture.target,
        &dir,
        "host-a",
        None,
        Some(fixture.digest()),
    )
    .unwrap();
    let worker = fixture.worker();
    let mut installed = Vec::new();
    for _ in 0..3 {
        let value = preview(
            &fixture.target,
            &dir,
            "host-a",
            fixture.host.clone(),
            initial.spec_digest.clone(),
            Vec::new(),
        )
        .unwrap();
        let saved = load_preview(
            &fixture.target,
            &dir,
            "host-a",
            None,
            value["digest"].as_str(),
        )
        .unwrap();
        let verified = verified_snapshot(&fixture.target, &saved).unwrap();
        let job = worker
            .install(
                &saved.operation_id,
                &verified,
                &saved.plan.digest,
                Cancellation::default(),
            )
            .await
            .unwrap();
        assert_eq!(job.state, State::Installed);
        installed.push(saved.operation_id);
    }
    std::fs::create_dir_all(fixture.host.install_root.join(".stray")).unwrap();
    installed.sort();
    let mut observed = Vec::new();
    let mut after = None;
    loop {
        let page = handle(
            &fixture.target,
            "host-a",
            fixture.host.clone(),
            Request::List {
                after_operation_id: after,
                limit: Some(1),
            },
            None,
            Some(OBSERVATION),
        )
        .await
        .unwrap();
        let jobs = page["installations"].as_array().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["receipt"]["summary"], true);
        assert!(jobs[0]["receipt"].get("manifest").is_none());
        for field in [
            "home",
            "directory",
            "owner",
            "process",
            "scope",
            "spawn_pending",
            "boot",
        ] {
            assert!(jobs[0].get(field).is_none(), "{field}");
        }
        observed.push(jobs[0]["operation_id"].as_str().unwrap().to_owned());
        after = page["next_operation_id"].as_str().map(str::to_owned);
        if after.is_none() {
            break;
        }
    }
    assert_eq!(observed, installed);
    assert!(handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::List {
            after_operation_id: None,
            limit: Some(MAX_LIST_LIMIT + 1)
        },
        None,
        Some(OBSERVATION)
    )
    .await
    .is_err());
    assert!(!fixture.target.engines.exists());
}

#[tokio::test] // T58 / ADR 0044 §4
async fn missing_status_and_cancel_durably_close_admission_across_reopen() {
    for cancel in [false, true] {
        let fixture = Fixture::new().await;
        let request = if cancel {
            Request::Cancel {
                operation_id: fixture.operation().into(),
            }
        } else {
            Request::Status {
                operation_id: fixture.operation().into(),
            }
        };
        let value = handle(
            &fixture.target,
            "host-a",
            fixture.host.clone(),
            request,
            None,
            Some(OBSERVATION),
        )
        .await
        .unwrap();
        assert_eq!(value["state"], "cancelled");
        assert_eq!(value["charged"], false);
        assert_eq!(value["disk_bytes"], 0);
        assert_eq!(value["error"], "never_started");
        // Re-open all service state rather than retaining an in-memory worker.
        let dir = state(&fixture.target).unwrap();
        let late = start(
            &fixture.target,
            &dir,
            "host-a",
            fixture.worker(),
            Some(fixture.operation()),
            fixture.digest(),
            "tensorfold",
        )
        .await
        .unwrap();
        assert_eq!(late["state"], "cancelled");
        assert!(!fixture.host.install_root.exists());
    }
}

#[tokio::test] // T58
async fn wrong_name_does_not_burn_consent_and_backend_selects_prefix_with_both_outputs() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    assert!(start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "typo"
    )
    .await
    .is_err());
    start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
    std::fs::create_dir(
        fixture
            .host
            .install_root
            .join(fixture.operation())
            .join("venv"),
    )
    .unwrap();
    let done = fixture.status().await;
    let command = done["registration_command"].as_str().unwrap();
    assert!(command.contains("/prefix' --name "), "{command}");
    assert!(!command.contains("/venv'"));
}

#[test] // T58
fn torn_upload_tail_resumes_only_matching_overlap() {
    let home = tempfile::tempdir().unwrap();
    let target = Target {
        role_document: home.path().join("host.yaml"),
        kind: host_admin::RoleKind::Host,
        engines: home.path().join("engines.yaml"),
        state_dir: home.path().join("state"),
        socket: home.path().join("role.sock"),
    };
    let dir = state(&target).unwrap();
    let bytes = b"complete tiny upload";
    let hash = super::super::digest(bytes);
    dir.write(&PathBuf::from(format!("uploads/{hash}")), &bytes[..3])
        .unwrap();
    assert!(upload(&dir, &hash, 0, &hex::encode(b"bad"), false).is_err());
    let done = upload(&dir, &hash, 0, &hex::encode(bytes), true).unwrap();
    assert_eq!(done["offset"], bytes.len());
    assert_eq!(blob(&dir, &hash).unwrap(), bytes);
}

#[tokio::test] // T58
async fn stale_uninstall_clears_intent_and_removed_reply_recovers_after_restart() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
    let usage = Usage::default();
    let error = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Uninstall {
            operation_id: fixture.operation().into(),
            digest: "0".repeat(64),
            confirm_name: fixture.operation().into(),
        },
        Some(&usage),
        Some(OBSERVATION),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "confirmation_stale");
    assert_eq!(fixture.status().await["uninstall_pending"], false);
    // Even a wide installation returns bounded names, not a path list.
    let installation = fixture.host.install_root.join(fixture.operation());
    for i in 0..20 {
        std::fs::create_dir(installation.join(format!("extra-{i}"))).unwrap();
    }
    let long = "x".repeat(200);
    for i in 0..256 {
        std::fs::File::create(installation.join("extra-0").join(format!("{long}-{i}"))).unwrap();
    }
    let plan = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::UninstallPreview {
            operation_id: fixture.operation().into(),
        },
        Some(&usage),
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert!(plan.get("files").is_none());
    let inventory_path = Path::new(plan["inventory_path"].as_str().unwrap());
    let bytes = std::fs::read(inventory_path).unwrap();
    assert!(bytes.len() > INLINE_RESULT_BYTES);
    assert!(serde_json::to_vec(&plan).unwrap().len() < INLINE_RESULT_BYTES);
    let entries: Vec<super::super::safe_fs::Entry> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(plan["entry_count"], entries.len());
    assert_eq!(
        plan["total_bytes"],
        entries.iter().map(|e| e.bytes).sum::<u64>()
    );
    assert!(entries.iter().all(|e| e.sha256.is_none()));
    assert_eq!(plan["inventory_sha256"], super::super::digest(&bytes));
    let receipt = fixture
        .host
        .install_root
        .join(fixture.operation())
        .join("receipt.complete.json");
    assert_eq!(
        plan["receipt_sha256"],
        super::super::digest(&std::fs::read(receipt).unwrap())
    );
    let directories: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            entry
                .path
                .strip_suffix('/')
                .filter(|name| !name.contains('/'))
        })
        .collect();
    assert_eq!(plan["top_level_directory_count"], directories.len());
    assert_eq!(plan["top_level_directories"], json!(&directories[..16]));
    let remove = || {
        handle(
            &fixture.target,
            "host-a",
            fixture.host.clone(),
            Request::Uninstall {
                operation_id: fixture.operation().into(),
                digest: plan["digest"].as_str().unwrap().into(),
                confirm_name: fixture.operation().into(),
            },
            Some(&usage),
            Some(OBSERVATION),
        )
    };
    // A genuine over-limit tree is a measured preflight refusal, not a
    // partial removal. No deletion intent survives this failed confirmation.
    let excess = installation.join("too-deep");
    std::fs::create_dir_all((0..64).fold(excess.clone(), |p, _| p.join("d"))).unwrap();
    let refusal = admin_error(remove().await.unwrap_err());
    assert_eq!(refusal.code, "uninstall_inventory_limit");
    assert!(refusal.message.contains("depth: observed 65, limit 64"));
    assert!(installation.join("prefix/bin/fixture").is_file());
    assert!(!snapshot_path(&fixture.target, fixture.operation())
        .join("uninstall-intent")
        .exists());
    std::fs::remove_dir_all(excess).unwrap();
    remove().await.unwrap();
    assert!(!inventory_path.exists());
    // Model a crash after deletion but before the tombstone was published.
    dir.remove(&PathBuf::from(format!(
        "tombstones/{}.json",
        fixture.operation()
    )))
    .unwrap();
    let recovered = fixture.status().await;
    assert_eq!(recovered["state"], "uninstalled");
    assert_eq!(recovered["charged"], false);
}

#[tokio::test] // T58
async fn abandoned_operation_remains_closed_after_host_process_restart() {
    let fixture = Fixture::new().await;
    assert_eq!(fixture.status().await["charged"], false);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "engine_install::service::tests::abandoned_restart_child",
        ])
        .env("KEYSTONE_T58_RESTART_HOME", fixture._home.path())
        .env(
            "KEYSTONE_T58_RESTART_HOST",
            serde_json::to_string(&fixture.host).unwrap(),
        )
        .env("KEYSTONE_T58_RESTART_OPERATION", fixture.operation())
        .env("KEYSTONE_T58_RESTART_DIGEST", fixture.digest());
    let output = tokio::task::spawn_blocking(move || child.output().unwrap())
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    assert!(!fixture.host.install_root.exists());
}

#[tokio::test] // T58: subprocess half of the actual host-restart regression.
async fn abandoned_restart_child() {
    let Some(home) = std::env::var_os("KEYSTONE_T58_RESTART_HOME") else {
        return;
    };
    let home = PathBuf::from(home);
    let target = Target {
        role_document: home.join("host.yaml"),
        kind: host_admin::RoleKind::Standalone,
        engines: home.join("engines.yaml"),
        state_dir: home.join("state"),
        socket: home.join("role.sock"),
    };
    let host: HostFacts =
        serde_json::from_str(&std::env::var("KEYSTONE_T58_RESTART_HOST").unwrap()).unwrap();
    let operation = std::env::var("KEYSTONE_T58_RESTART_OPERATION").unwrap();
    let digest = std::env::var("KEYSTONE_T58_RESTART_DIGEST").unwrap();
    let value = handle(
        &target,
        "host-a",
        host.clone(),
        Request::Status {
            operation_id: operation.clone(),
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert_eq!(value["state"], "cancelled");
    let value = start(
        &target,
        &state(&target).unwrap(),
        "host-a",
        worker(host, Some(OBSERVATION)).unwrap(),
        Some(&operation),
        &digest,
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(value["charged"], false);
    assert_eq!(value["error"], "never_started");
}

fn expire(file: std::fs::File) {
    file.set_times(std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
        .unwrap();
}

#[tokio::test] // T58
async fn staging_expiry_abandons_only_unstarted_payloads_and_does_not_cap_authority() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    let preview_path = PathBuf::from(format!("previews/{}/preview.json", fixture.operation()));
    expire(dir.open_file_write(&preview_path).unwrap());
    // Retained authority bytes are reported in real disk/headroom accounting,
    // but cannot permanently exhaust the transient transfer quota.
    let authority = dir
        .create_new_file(Path::new("tombstones/authority-fixture"))
        .unwrap();
    authority.set_len(MAX_STAGING_BYTES).unwrap();
    let saved = load_preview(
        &fixture.target,
        &dir,
        "host-a",
        Some(fixture.operation()),
        None,
    )
    .unwrap();
    let old_blob = PathBuf::from(format!("blobs/{}", saved.spec_digest));
    expire(dir.open_file_write(&old_blob).unwrap());
    staging_budget(&dir, 0, 0).unwrap();
    assert!(dir.open_file(&old_blob).is_err());
    assert!(!snapshot_path(&fixture.target, fixture.operation())
        .join("inputs")
        .exists());
    let late = start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(late["state"], "cancelled");
    assert!(!fixture.host.install_root.exists());

    let active = Fixture::new().await;
    let dir = state(&active.target).unwrap();
    let (worker, calls, _release) = gated(&active);
    start(
        &active.target,
        &dir,
        "host-a",
        worker,
        None,
        active.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    entered(&calls).await;
    expire(
        dir.open_file_write(&PathBuf::from(format!(
            "previews/{}/preview.json",
            active.operation()
        )))
        .unwrap(),
    );
    staging_budget(&dir, 0, 0).unwrap();
    assert!(snapshot_path(&active.target, active.operation())
        .join("inputs/engine.yaml")
        .is_file());
    handle(
        &active.target,
        "host-a",
        active.host.clone(),
        Request::Cancel {
            operation_id: active.operation().into(),
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
}

#[tokio::test] // T58
async fn uninstall_inventory_checks_recorded_size_without_rehashing_payload() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    let worker = fixture.worker();
    start(
        &fixture.target,
        &dir,
        "host-a",
        worker.clone(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
    let before = worker
        .uninstall_preview(fixture.operation(), &Usage::default())
        .unwrap();
    // Empty directories are removal targets too. Changing one revokes consent.
    let empty = fixture
        .host
        .install_root
        .join(fixture.operation())
        .join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert_eq!(
        worker
            .uninstall(fixture.operation(), &before.digest, &Usage::default())
            .unwrap_err()
            .to_string(),
        "confirmation_stale"
    );
    std::fs::remove_dir(&empty).unwrap();
    let executable = fixture
        .host
        .install_root
        .join(fixture.operation())
        .join("prefix/bin/fixture");
    std::fs::write(&executable, b"new").unwrap();
    let same_size = worker
        .uninstall_preview(fixture.operation(), &Usage::default())
        .unwrap();
    assert_eq!(before.digest, same_size.digest);
    std::fs::write(&executable, b"larger").unwrap();
    assert_eq!(
        worker
            .uninstall(fixture.operation(), &before.digest, &Usage::default())
            .unwrap_err()
            .to_string(),
        "confirmation_stale"
    );
    assert!(executable.is_file());
    assert_eq!(
        worker
            .uninstall_preview(fixture.operation(), &Usage::default())
            .unwrap_err()
            .to_string(),
        "invalid_complete_receipt"
    );
}

#[tokio::test] // T58 / ADR 0044 §4
async fn uninstall_reconciliation_revokes_queued_consent_but_allows_fresh_preview() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
    let usage = Usage::default();
    let preview = || Request::UninstallPreview {
        operation_id: fixture.operation().into(),
    };
    let first = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        preview(),
        Some(&usage),
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    let digest = first["digest"].as_str().unwrap();
    let reconciled = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::ReconcileUninstall {
            operation_id: fixture.operation().into(),
            digest: digest.into(),
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert_eq!(reconciled["uninstall_pending"], false);
    let late = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Uninstall {
            operation_id: fixture.operation().into(),
            digest: digest.into(),
            confirm_name: fixture.operation().into(),
        },
        Some(&usage),
        Some(OBSERVATION),
    )
    .await
    .unwrap_err();
    assert_eq!(late.to_string(), "confirmation_stale");
    assert!(fixture.host.install_root.join(fixture.operation()).is_dir());
    let second = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        preview(),
        Some(&usage),
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert_ne!(first["digest"], second["digest"]);
    // A delayed reconciliation of an old claim must not revoke newer consent.
    handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::ReconcileUninstall {
            operation_id: fixture.operation().into(),
            digest: digest.into(),
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    let done = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Uninstall {
            operation_id: fixture.operation().into(),
            digest: second["digest"].as_str().unwrap().into(),
            confirm_name: fixture.operation().into(),
        },
        Some(&usage),
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert_eq!(done["state"], "uninstalled");
}

#[tokio::test] // T58: a new device number cannot authorize deletion or hide a missing mount.
async fn uninstall_after_device_renumbering_reconciles_only_verified_absence() {
    let fixture = Fixture::new().await;
    let operation = fixture.operation();
    let parent = crate::engine_install::root(&fixture.host).unwrap();
    let installation = fixture.host.install_root.join(operation);
    let root = Directory::create(&installation).unwrap();
    let mut parent_id = parent.identity().unwrap();
    let mut root_id = root.identity().unwrap();
    parent_id.device ^= 1;
    root_id.device ^= 1;
    let marker = removal_parent_marker(&parent).unwrap();
    let snapshot = Directory::open(&snapshot_path(&fixture.target, operation)).unwrap();
    let intent = RemovalIntent {
        digest: fixture.digest().into(),
        owner: Some(crate::engine_install::RemovalOwner {
            root: root_id,
            parent: parent_id,
            plan_digest: fixture.digest().into(),
            receipt_sha256: None,
            recorded: 0,
        }),
        parent_marker: Some(marker),
    };
    snapshot
        .write_json(Path::new("uninstall-intent"), &intent)
        .unwrap();
    let refusal = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::UninstallPreview {
            operation_id: operation.into(),
        },
        Some(&Usage::default()),
        Some(OBSERVATION),
    )
    .await
    .unwrap_err();
    assert_eq!(refusal.to_string(), "uninstall_root_changed");
    assert_eq!(fixture.status().await["charged"], true);

    // The administrator removes only the original installation. Absence on an
    // empty or replacement mount is not evidence for releasing the charge.
    std::fs::remove_dir(installation).unwrap();
    let state = state(&fixture.target).unwrap();
    let reconcile = || {
        reconcile_uninstall(
            &fixture.target,
            &state,
            "host-a",
            operation,
            fixture.digest(),
        )
    };
    parent
        .remove_file_if_present(Path::new(PARENT_MARKER))
        .unwrap();
    assert_eq!(
        reconcile().unwrap_err().to_string(),
        "uninstall_root_changed"
    );
    assert!(tombstone(&state, "host-a", operation).unwrap().is_none());
    parent.write(Path::new(PARENT_MARKER), &marker).unwrap();
    let result = reconcile().unwrap();
    assert_eq!(result["state"], "uninstalled");
    assert_eq!(result["charged"], false);
}

#[tokio::test] // T58
async fn interrupted_uninstall_requires_fresh_consent_and_finishes_without_the_job_journal() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    start(
        &fixture.target,
        &dir,
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
    let usage = Usage::default();
    let installation = fixture.host.install_root.join(fixture.operation());
    let blocked = installation.join("read-only");
    let inside = blocked.join("editable");
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::write(inside.join("payload"), b"remove first").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let plan = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::UninstallPreview {
            operation_id: fixture.operation().into(),
        },
        Some(&usage),
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    let digest = plan["digest"].as_str().unwrap();
    let snapshot = Directory::open(&snapshot_path(&fixture.target, fixture.operation())).unwrap();
    // A writable child of a read-only directory guarantees one successful
    // unlink before EACCES, independent of readdir order.
    if let Err(e) = std::fs::File::create(blocked.join("probe")) {
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        let error = handle(
            &fixture.target,
            "host-a",
            fixture.host.clone(),
            Request::Uninstall {
                operation_id: fixture.operation().into(),
                digest: digest.into(),
                confirm_name: fixture.operation().into(),
            },
            Some(&usage),
            Some(OBSERVATION),
        )
        .await
        .unwrap_err();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(admin_error(error).code, "uninstall_interrupted");
        assert!(!inside.join("payload").exists());
    } else {
        // A privileged test process can bypass DAC. Model a crash at the
        // same checkpoint rather than weakening the recovery assertions.
        std::fs::remove_file(blocked.join("probe")).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = fixture
            .worker()
            .uninstall_preview(fixture.operation(), &usage)
            .unwrap()
            .owner;
        snapshot
            .write_json(
                Path::new("uninstall-intent"),
                &RemovalIntent {
                    digest: digest.into(),
                    owner: Some(owner),
                    parent_marker: Some(
                        removal_parent_marker(
                            &Directory::open(&fixture.host.install_root).unwrap(),
                        )
                        .unwrap(),
                    ),
                },
            )
            .unwrap();
        std::fs::remove_file(inside.join("payload")).unwrap();
    }
    // The filesystem chooses unlink order. Exercise the worst remaining
    // tree: neither the job record, receipt nor original worker lock survives.
    let remaining_dir = Directory::open(&installation).unwrap();
    for name in ["job.json", "receipt.complete.json", ".lock"] {
        remaining_dir
            .remove_file_if_present(Path::new(name))
            .unwrap();
    }
    let value = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::ReconcileUninstall {
            operation_id: fixture.operation().into(),
            digest: digest.into(),
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert_eq!(value["uninstall_pending"], true);
    let error = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Uninstall {
            operation_id: fixture.operation().into(),
            digest: digest.into(),
            confirm_name: fixture.operation().into(),
        },
        Some(&usage),
        Some(OBSERVATION),
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "confirmation_stale");
    assert!(snapshot.open_file(Path::new("uninstall-intent")).is_ok());
    assert_eq!(fixture.status().await["charged"], true);
    let preview = || {
        handle(
            &fixture.target,
            "host-a",
            fixture.host.clone(),
            Request::UninstallPreview {
                operation_id: fixture.operation().into(),
            },
            Some(&usage),
            Some(OBSERVATION),
        )
    };
    // A freed inode can be reused. Model a prior birth time with the very
    // same device and inode; reusing an old consent must not touch this tree.
    let intent_path = Path::new("uninstall-intent");
    let original = snapshot.read(intent_path, 4096).unwrap();
    let mut recycled: Value = serde_json::from_slice(&original).unwrap();
    assert!(recycled["owner"]["root"].get("birth_time").is_some());
    if let Ok(created) = std::fs::metadata(&installation).unwrap().created() {
        let t = created.duration_since(std::time::UNIX_EPOCH).unwrap();
        assert_eq!(
            recycled["owner"]["root"]["birth_time"],
            json!({"seconds": t.as_secs(), "nanoseconds": t.subsec_nanos()})
        );
    }
    recycled["owner"]["root"]["birth_time"] = json!({"seconds": -1, "nanoseconds": 123});
    snapshot.write_json(intent_path, &recycled).unwrap();
    assert_eq!(
        preview().await.unwrap_err().to_string(),
        "uninstall_root_changed"
    );
    assert!(installation.is_dir());
    // If the filesystem did not supply a birth time at the checkpoint,
    // a fresh preview can still use the recorded device and inode.
    recycled["owner"]["root"]["birth_time"] = Value::Null;
    snapshot.write_json(intent_path, &recycled).unwrap();
    assert_eq!(
        preview().await.unwrap()["receipt_sha256"],
        plan["receipt_sha256"]
    );
    snapshot.write(intent_path, &original).unwrap();
    // The interrupted operation must not adopt a replacement directory.
    let saved = fixture._home.path().join("original");
    std::fs::rename(&installation, &saved).unwrap();
    let replacement = Directory::create(&installation).unwrap();
    replacement.write(Path::new("keep"), b"not mine").unwrap();
    assert_eq!(
        preview().await.unwrap_err().to_string(),
        "uninstall_root_changed"
    );
    assert_eq!(replacement.read(Path::new("keep"), 8).unwrap(), b"not mine");
    std::fs::rename(&installation, fixture._home.path().join("replacement")).unwrap();
    std::fs::rename(saved, &installation).unwrap();
    let remaining = preview().await.unwrap();
    assert_eq!(remaining["receipt_sha256"], plan["receipt_sha256"]);
    assert_ne!(remaining["inventory_sha256"], plan["inventory_sha256"]);
    assert!(remaining["entry_count"].as_u64().unwrap() < plan["entry_count"].as_u64().unwrap());
    let confirm = |plan: &Value| {
        handle(
            &fixture.target,
            "host-a",
            fixture.host.clone(),
            Request::Uninstall {
                operation_id: fixture.operation().into(),
                confirm_name: fixture.operation().into(),
                digest: plan["digest"].as_str().unwrap().into(),
            },
            Some(&usage),
            Some(OBSERVATION),
        )
    };
    std::fs::write(installation.join("late"), b"late").unwrap();
    assert_eq!(
        confirm(&remaining).await.unwrap_err().to_string(),
        "confirmation_stale"
    );
    assert_eq!(fixture.status().await["uninstall_pending"], true);
    let fresh = preview().await.unwrap();
    assert_eq!(confirm(&fresh).await.unwrap()["state"], "uninstalled");
    assert!(!installation.exists());
    assert_eq!(fixture.status().await["charged"], false);
}

#[tokio::test] // T58 / ADR 0044 §5: restart/status/list never mint completion evidence.
async fn reconciled_job_cannot_publish_completion_and_resolve_keeps_private_usage_context() {
    let fixture = Fixture::new().await;
    let saved = load_preview(
        &fixture.target,
        &state(&fixture.target).unwrap(),
        "host-a",
        Some(fixture.operation()),
        None,
    )
    .unwrap();
    let mut job = fixture
        .worker()
        .install(
            fixture.operation(),
            &verified_snapshot(&fixture.target, &saved).unwrap(),
            &saved.plan.digest,
            Cancellation::default(),
        )
        .await
        .unwrap();
    assert_eq!(job.state, State::Installed);
    job.error = Some("failed at /home/me/private-state (pid 42)".into());
    let summary = job_value(
        &fixture.target,
        &fixture.worker(),
        job.clone(),
        Some(&saved),
    )
    .unwrap();
    assert_eq!(summary["error"], "installation_failed");
    for field in [
        "home",
        "directory",
        "owner",
        "process",
        "scope",
        "spawn_pending",
        "boot",
    ] {
        assert!(summary.get(field).is_none(), "{field}");
    }
    assert!(summary["receipt"].get("warnings").is_none());
    assert!(summary["receipt"].get("complete_receipt_path").is_none());
    job.error = Some(
        "git_version_unsupported: found Git 2.34.1; source staging requires Git >= 2.37.0".into(),
    );
    let summary = job_value(&fixture.target, &fixture.worker(), job, Some(&saved)).unwrap();
    assert_eq!(summary["error"], "git_version_unsupported");
    assert_eq!(
        summary["git_version"],
        json!({"found":"2.34.1","required":"2.37.0"})
    );
    let completion = snapshot_path(&fixture.target, fixture.operation()).join("completion.json");
    assert!(!completion.exists());
    let status = fixture.status().await;
    assert_eq!(status["state"], "installed");
    assert_eq!(status["registration_available"], false);
    assert_eq!(
        status["registration_unavailable_reason"],
        "completion_record_unavailable"
    );
    assert!(status.get("registration_command").is_none());
    handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::List {
            after_operation_id: None,
            limit: None,
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert!(!completion.exists());
    let resolved = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::Resolve {
            digest: None,
            operation_id: Some(fixture.operation().into()),
            spec_digest: None,
            files: None,
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert_eq!(
        resolved["directory"],
        json!(fixture.host.install_root.join(fixture.operation()))
    );

    let (target, host, operation, _home) = completed_fixture().await;
    let completion = snapshot_path(&target, &operation).join("completion.json");
    std::fs::remove_file(&completion).unwrap();
    handle(
        &target,
        "host-a",
        host.clone(),
        Request::Status {
            operation_id: operation,
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    handle(
        &target,
        "host-a",
        host,
        Request::List {
            after_operation_id: None,
            limit: None,
        },
        None,
        Some(OBSERVATION),
    )
    .await
    .unwrap();
    assert!(!completion.exists());
}

#[tokio::test] // T58 / ADR 0044 §5: reject tokens before opening snapshot paths.
async fn invalid_uninstall_operation_is_refused_before_snapshot_access() {
    let fixture = Fixture::new().await;
    let error = handle(
        &fixture.target,
        "host-a",
        fixture.host.clone(),
        Request::UninstallPreview {
            operation_id: "../outside".into(),
        },
        Some(&Usage::default()),
        Some(OBSERVATION),
    )
    .await
    .unwrap_err();
    assert_eq!(admin_error(error).code, "invalid_operation_id");
}

#[tokio::test] // T58: a missing operation is distinct from a lost retained preview.
async fn absent_operation_and_missing_preview_keep_their_named_refusals() {
    let fixture = Fixture::new().await;
    let usage = Usage::default();
    std::fs::remove_file(snapshot_path(&fixture.target, fixture.operation()).join("preview.json"))
        .unwrap();
    for (operation, reason) in [
        ("no-such-operation", "operation_not_found"),
        (fixture.operation(), "confirmation_stale"),
    ] {
        for request in [
            Request::Status {
                operation_id: operation.into(),
            },
            Request::UninstallPreview {
                operation_id: operation.into(),
            },
            Request::Uninstall {
                operation_id: operation.into(),
                confirm_name: operation.into(),
                digest: fixture.digest().into(),
            },
        ] {
            let error = handle(
                &fixture.target,
                "host-a",
                fixture.host.clone(),
                request,
                Some(&usage),
                Some(OBSERVATION),
            )
            .await
            .unwrap_err();
            assert_eq!(admin_error(error).code, reason);
        }
    }
    assert!(!fixture.host.install_root.exists());
}

#[test] // T58: preserve the worker's Git refusal and measured version detail.
fn git_version_refusal_keeps_typed_code_and_detail() {
    let error = admin_error(Error::refuse(
        "git_version_unsupported: found Git 2.34.1; source staging requires Git >= 2.37.0",
    ));
    assert_eq!(error.code, "git_version_unsupported");
    assert!(error.to_string().contains("2.34.1"));
    assert!(error.to_string().contains("2.37.0"));
}

#[test] // T58 / ADR 0044 §2: Git detail is closed, bounded and non-sensitive.
fn git_version_summary_accepts_only_measured_versions_or_fixed_tokens() {
    for (found, expected) in [
        ("2.34.1", "2.34.1"),
        ("unavailable", "unavailable"),
        ("unknown", "unknown"),
        ("/home/me/private", "unknown"),
        ("2.34.1 /home/me/private", "unknown"),
        ("2..1", "unknown"),
        ("2.34.1\nprivate", "unknown"),
    ] {
        assert_eq!(
            git_version_found(&format!(
                "git_version_unsupported: found Git {found}; source staging requires Git >= 2.37.0"
            )),
            expected,
        );
    }
    assert_eq!(git_version_found("arbitrary /home/me/private"), "unknown");
}

// T58 / ADR 0044 §4: failed builds can replace files, but log export must
// neither follow their links nor make status/settlement fail with native I/O.
#[tokio::test]
async fn failed_status_refuses_replaced_log_links() {
    let fixture = Fixture::new().await;
    start(
        &fixture.target,
        &state(&fixture.target).unwrap(),
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
    let worker = fixture.worker();
    let mut job = worker.inspect(fixture.operation()).unwrap();
    job.state = State::Failed;
    job.error = Some("command_failed".into());
    let outside = fixture._home.path().join("outside-secret");
    std::fs::write(&outside, "fixture-outside-secret").unwrap();
    let log = job.directory.join("build.log");
    for hard_link in [false, true] {
        std::fs::remove_file(&log).unwrap();
        if hard_link {
            std::fs::hard_link(&outside, &log).unwrap();
        } else {
            std::os::unix::fs::symlink(&outside, &log).unwrap();
        }
        let mut summary = job_value(&fixture.target, &worker, job.clone(), None).unwrap();
        job_log(&worker, fixture.operation(), &mut summary);
        assert_eq!(summary["error"], "command_failed");
        assert_eq!(summary["log_status"], "unreadable");
        assert!(summary.get("log_tail").is_none());
        assert!(!summary.to_string().contains("fixture-outside-secret"));
    }
}

// Optional diagnostics must not turn terminal accounting evidence into a
// staging-dependent transfer, even with JSON-expanding control characters.
#[tokio::test]
async fn failed_status_stays_inline_when_staging_is_busy_or_full() {
    let fixture = Fixture::new().await;
    start(
        &fixture.target,
        &state(&fixture.target).unwrap(),
        "host-a",
        fixture.worker(),
        None,
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
    let worker = fixture.worker();
    let mut job = worker.inspect(fixture.operation()).unwrap();
    job.state = State::Failed;
    job.error = Some("command_failed".into());
    let directory = Directory::open(&job.directory).unwrap();
    directory
        .write(
            Path::new("build.log"),
            format!(
                "{}last diagnostic\n",
                "progress\t\u{1b}[31m\u{9b}\n".repeat(9000)
            )
            .as_bytes(),
        )
        .unwrap();
    let mut summary = job_value(&fixture.target, &worker, job, None).unwrap();
    job_log(&worker, fixture.operation(), &mut summary);
    let dir = state(&fixture.target).unwrap();
    for full in [false, true] {
        let held = if full {
            dir.create_new_file(Path::new("results/full-fixture"))
                .unwrap()
                .set_len(MAX_STAGING_BYTES)
                .unwrap();
            None
        } else {
            Some(staging_lock(&dir).unwrap())
        };
        let reply = result_envelope(
            &fixture.target,
            with_staging(summary.clone(), &dir).unwrap(),
        )
        .unwrap();
        assert_eq!(reply["operation_id"], fixture.operation());
        assert_eq!(reply["state"], "failed");
        assert_eq!(reply["charged"], false);
        assert!(reply.get("result_digest").is_none());
        assert!(serde_json::to_vec(&reply).unwrap().len() <= INLINE_RESULT_BYTES);
        assert!(reply["log_tail"]
            .as_str()
            .unwrap()
            .ends_with("last diagnostic\n"));
        assert_eq!(reply["log_tail_truncated"], true);
        drop(held);
    }
}

#[tokio::test] // T58: contention is retryable; it is not evidence of a consumer.
async fn contended_admission_refuses_controls_and_leaves_reconciliation_pending() {
    let fixture = Fixture::new().await;
    let dir = state(&fixture.target).unwrap();
    let snapshot = Directory::open(&snapshot_path(&fixture.target, fixture.operation())).unwrap();
    let held = Lock::acquire(&snapshot, Path::new(".start.lock"), true)
        .unwrap()
        .unwrap();
    for request in [
        Request::Start {
            operation_id: Some(fixture.operation().into()),
            digest: fixture.digest().into(),
            confirm_name: "tensorfold".into(),
            spec_digest: None,
            files: None,
        },
        Request::Status {
            operation_id: fixture.operation().into(),
        },
        Request::Cancel {
            operation_id: fixture.operation().into(),
        },
        Request::UninstallPreview {
            operation_id: fixture.operation().into(),
        },
        Request::Uninstall {
            operation_id: fixture.operation().into(),
            digest: fixture.digest().into(),
            confirm_name: fixture.operation().into(),
        },
    ] {
        let refusal = tokio::time::timeout(
            Duration::from_millis(100),
            handle(
                &fixture.target,
                "host-a",
                fixture.host.clone(),
                request,
                Some(&Usage::default()),
                Some(OBSERVATION),
            ),
        )
        .await
        .expect("a busy lock must not retain an administration slot")
        .unwrap_err();
        assert_eq!(admin_error(refusal).code, "installation_busy");
    }
    let pending = reconcile_uninstall(
        &fixture.target,
        &dir,
        "host-a",
        fixture.operation(),
        fixture.digest(),
    )
    .unwrap();
    assert_eq!(pending["state"], "pending");
    assert_eq!(pending["uninstall_pending"], true);
    drop(held);
    let retained = reconcile_uninstall(
        &fixture.target,
        &dir,
        "host-a",
        fixture.operation(),
        fixture.digest(),
    )
    .unwrap();
    assert_eq!(retained["uninstall_pending"], false);
}

#[tokio::test]
async fn contended_install_root_refuses_start_and_uninstall_without_waiting() {
    let fixture = Fixture::new().await;
    let root = super::super::root(&fixture.host).unwrap();
    let _held = Lock::acquire(&root, Path::new(".lock"), true)
        .unwrap()
        .unwrap();
    let refused = tokio::time::timeout(
        Duration::from_millis(100),
        start(
            &fixture.target,
            &state(&fixture.target).unwrap(),
            "host-a",
            fixture.worker(),
            Some(fixture.operation()),
            fixture.digest(),
            "tensorfold",
        ),
    )
    .await
    .expect("root contention must not retain the start reply")
    .unwrap_err();
    assert_eq!(admin_error(refused).code, "installation_busy");
    let refused = fixture
        .worker()
        .uninstall(fixture.operation(), fixture.digest(), &Usage::default())
        .unwrap_err();
    assert_eq!(admin_error(refused).code, "installation_busy");
}

#[tokio::test] // T57/T58
async fn injected_low_memory_and_disk_refuse_before_admission_then_roomy_sample_succeeds() {
    for (observation, code) in [
        (
            ResourceObservation {
                memory_available: 0,
                ..OBSERVATION
            },
            "insufficient_memory_headroom",
        ),
        (
            ResourceObservation {
                disk_available: 0,
                ..OBSERVATION
            },
            "insufficient_disk_headroom",
        ),
    ] {
        let fixture = Fixture::new().await;
        let error = start(
            &fixture.target,
            &state(&fixture.target).unwrap(),
            "host-a",
            fixture.worker().with_observation(observation),
            Some(fixture.operation()),
            fixture.digest(),
            "tensorfold",
        )
        .await
        .unwrap_err();
        let refusal = admin_error(error);
        assert_eq!(refusal.code, code);
        let resource = if code == "insufficient_memory_headroom" {
            "memory"
        } else {
            "disk"
        };
        let requested = fixture.plan["limits"][resource].as_u64().unwrap();
        assert!(refusal
            .message
            .contains(&format!("requested {requested} bytes")));
        assert!(refusal.message.contains("available 0 bytes"));
        assert!(!Path::new(fixture.plan["destination"].as_str().unwrap()).exists());
    }
    let fixture = Fixture::new().await;
    start(
        &fixture.target,
        &state(&fixture.target).unwrap(),
        "host-a",
        fixture.worker(),
        Some(fixture.operation()),
        fixture.digest(),
        "tensorfold",
    )
    .await
    .unwrap();
    assert_eq!(fixture.terminal().await["state"], "installed");
}
