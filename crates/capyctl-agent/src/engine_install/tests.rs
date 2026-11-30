//! T55: leaf-worker ownership and confinement evidence, always temporary/offline.
use super::*;

fn job(path: &Path) -> Job {
    Job {
        schema_version: 1,
        operation_id: "test".into(),
        spec_digest: "a".repeat(64),
        plan_digest: "b".repeat(64),
        directory: path.into(),
        home: path.parent().unwrap().into(),
        state: State::Building,
        limits: Limits {
            memory: 64 << 20,
            swap: 0,
            cpus: 1,
            timeout: 5,
            disk: 16 << 20,
            processes: 32,
        },
        charged: true,
        disk_bytes: 0,
        error: None,
        process: None,
        owner: process::Identity::read(std::process::id()).unwrap(),
        spawn_pending: false,
        scope: None,
    }
}
fn worker(home: &Path) -> Worker {
    Worker::new(
        HostFacts {
            platform: spec::Platform {
                os: "linux".into(),
                arch: std::env::consts::ARCH.into(),
            },
            python: None,
            policy: Limits {
                memory: 64 << 20,
                swap: 0,
                cpus: 1,
                timeout: 5,
                disk: 16 << 20,
                processes: 32,
            },
            cgroup_available: false,
            strict_sandbox_available: false,
            install_root: home.join("installs"),
            home: home.into(),
            tool_directories: Vec::new(),
            allowed_mirror_origins: Vec::new(),
        },
        Arc::new(LocalInputs::default()),
        0,
        0,
    )
}
#[test] // T55
fn uncertain_spawn_retains_its_charge_and_incomplete_output_is_never_installed() {
    let home = tempfile::tempdir().unwrap();
    let worker = worker(home.path());
    let root = root(&worker.host).unwrap();
    root.create_dir(Path::new("test")).unwrap();
    let dir = safe_fs::Directory::open(&worker.host.install_root.join("test")).unwrap();
    dir.write(Path::new(".lock"), b"").unwrap();
    let mut job = job(&worker.host.install_root.join("test"));
    job.spawn_pending = true;
    dir.create_dir(Path::new("prefix")).unwrap();
    dir.write(Path::new("prefix/partial"), b"not installed")
        .unwrap();
    persist(&dir, &job).unwrap();
    let reconciled = worker.reconcile("test").unwrap();
    assert_eq!(reconciled.state, State::OutcomeUnknown);
    assert!(reconciled.charged);
    assert!(dir.read(Path::new("prefix/partial"), 32).is_ok());
    assert!(worker.receipt("test").is_err());
    assert!(worker.uninstall_preview("test", &Usage::default()).is_err());
}
#[tokio::test] // T55
async fn owned_log_is_bounded_and_redacted() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("test");
    let dir = safe_fs::Directory::create(&path).unwrap();
    dir.create_dir(Path::new("home")).unwrap();
    let mut job = job(&path);
    let mut runner = process::Runner {
        job: &mut job,
        dir: &dir,
        cancel: Arc::new(AtomicBool::new(false)),
        deadline: Instant::now() + Duration::from_secs(5),
        scope: None,
        log: Vec::new(),
        last_output: Vec::new(),
    };
    runner
        .run(
            &[
                "/usr/bin/python3".into(),
                "-I".into(),
                "-B".into(),
                "-c".into(),
                "print('token=fixture-sensitive-value'); print('x'*200000); print('failure-tail-window')".into(),
            ],
            &path,
            &BTreeMap::new(),
        )
        .await
        .unwrap();
    assert!(runner.log.len() <= 65536);
    assert!(!String::from_utf8_lossy(&runner.log).contains("fixture-sensitive-value"));
    assert!(String::from_utf8_lossy(&runner.log).contains("[redacted]"));
    assert!(String::from_utf8_lossy(&runner.log).contains("failure-tail-window"));
    assert!(log_truncated(&runner.log));
}
#[tokio::test] // T55
#[ignore = "requires delegated cgroup-v2 memory/swap/CPU/pids controllers and cgroup.kill; run explicitly on a delegated host"]
async fn cgroup_oom_stops_only_the_install_worker() {
    let parent = limits::delegated_parent()
        .expect("required delegated cgroup-v2 controllers and cgroup.kill unavailable");
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("test");
    let dir = safe_fs::Directory::create(&path).unwrap();
    dir.create_dir(Path::new("home")).unwrap();
    let mut job = job(&path);
    let scope =
        limits::Scope::create(&parent, &ulid::Ulid::new().to_string(), &job.limits).unwrap();
    let mut unrelated = std::process::Command::new("/usr/bin/python3")
        .args(["-I", "-B", "-c", "import time; time.sleep(20)"])
        .spawn()
        .unwrap();
    let mut runner = process::Runner {
        job: &mut job,
        dir: &dir,
        cancel: Arc::new(AtomicBool::new(false)),
        deadline: Instant::now() + Duration::from_secs(5),
        scope: Some(scope.path.clone()),
        log: Vec::new(),
        last_output: Vec::new(),
    };
    let result = runner
        .run(
            &[
                "/usr/bin/python3".into(),
                "-I".into(),
                "-B".into(),
                "-c".into(),
                "a=bytearray(256*1024*1024)".into(),
            ],
            &path,
            &BTreeMap::new(),
        )
        .await;
    assert!(unrelated.try_wait().unwrap().is_none());
    unrelated.kill().unwrap();
    unrelated.wait().unwrap();
    assert!(result.unwrap_err().to_string().contains("oom"));
    assert!(runner.job.process.is_none());
}
#[tokio::test] // T55
#[ignore = "requires delegated cgroup-v2 controllers, cgroup.kill and offline filesystem/network confinement; run explicitly on a delegated host"]
async fn strict_scope_denies_network_and_outside_writes() {
    let parent = limits::delegated_parent()
        .expect("required delegated cgroup-v2 controllers and cgroup.kill unavailable");
    assert!(
        inputs::sandbox_available().await,
        "offline filesystem/network confinement unavailable"
    );
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("test");
    let dir = safe_fs::Directory::create(&path).unwrap();
    dir.create_dir(Path::new("home")).unwrap();
    let outside = home.path().join("outside");
    std::fs::write(&outside, b"canary").unwrap();
    let mut job = job(&path);
    let scope =
        limits::Scope::create(&parent, &ulid::Ulid::new().to_string(), &job.limits).unwrap();
    let network = std::fs::read_link("/proc/self/ns/net").unwrap();
    let code=format!("import os,socket\nassert os.readlink('/proc/self/ns/net') != {:?}, 'host network namespace exposed'\nassert [name for _,name in socket.if_nameindex()] == ['lo']\ntry:\n open({:?},'w').write('changed')\n raise AssertionError('outside write permitted')\nexcept OSError: pass",network.to_str().unwrap(),outside.to_str().unwrap());
    let invocation = inputs::confine(
        Invocation {
            argv: vec![
                "/usr/bin/python3".into(),
                "-I".into(),
                "-B".into(),
                "-c".into(),
                code,
            ],
            cwd: path.clone(),
            env: BTreeMap::new(),
        },
        &path,
    )
    .unwrap();
    let mut runner = process::Runner {
        job: &mut job,
        dir: &dir,
        cancel: Arc::new(AtomicBool::new(false)),
        deadline: Instant::now() + Duration::from_secs(5),
        scope: Some(scope.path.clone()),
        log: Vec::new(),
        last_output: Vec::new(),
    };
    runner
        .run(&invocation.argv, &invocation.cwd, &invocation.env)
        .await
        .unwrap();
    assert_eq!(std::fs::read(outside).unwrap(), b"canary");
}

#[test] // T55
fn exact_context_preserves_header_like_content_and_line_endings() {
    let home = tempfile::tempdir().unwrap();
    let dir = safe_fs::Directory::create(&home.path().join("receipt")).unwrap();
    dir.create_dir(Path::new("source")).unwrap();
    dir.write(Path::new("source/message.txt"), b"-- before\nlast\n")
        .unwrap();
    let bytes=b"diff --git a/message.txt b/message.txt\n--- a/message.txt\n+++ b/message.txt\n@@ -1,2 +1,2 @@\n--- before\n+-- after\n last\n".to_vec();
    let patch = spec::VerifiedPatch {
        declaration: spec::Patch {
            path: "change.diff".into(),
            sha256: digest(&bytes),
            strip: 1,
        },
        bytes,
        targets: vec!["message.txt".into()],
    };
    verify_patch_context(&dir, &patch).unwrap();
    dir.write(Path::new("source/message.txt"), b"-- before\r\nlast\r\n")
        .unwrap();
    assert!(verify_patch_context(&dir, &patch)
        .unwrap_err()
        .to_string()
        .contains("patch_context_mismatch"));
}

#[test] // T55
fn a_crash_before_the_first_command_still_produces_a_failure_receipt() {
    let home = tempfile::tempdir().unwrap();
    let worker = worker(home.path());
    let value = serde_json::json!({"schema_version":1,"kind":"engine_install","engine":"tensorfold",
        "platform":worker.host.platform,"archive":{"url":"https://example.invalid/tiny.tar","bytes":3},
        "build":{"backend":"native_archive","limits":{"memory":"64MiB","swap":"0GiB","cpus":1,"timeout":"5s","disk":"16MiB","processes":32}}});
    let file = home.path().join("engine.yaml");
    std::fs::write(&file, value.to_string()).unwrap();
    let verified = spec::load(&file).unwrap();
    let plan = spec::preview(&verified, &worker.host).unwrap();
    let root = root(&worker.host).unwrap();
    root.create_dir(Path::new("test")).unwrap();
    let path = worker.host.install_root.join("test");
    let dir = safe_fs::Directory::open(&path).unwrap();
    dir.write(Path::new(".lock"), b"").unwrap();
    let mut job = job(&path);
    job.state = State::Planned;
    job.spec_digest = plan.spec_digest.clone();
    job.plan_digest = plan.digest.clone();
    dir.write(Path::new("plan.json"), &serde_json::to_vec(&plan).unwrap())
        .unwrap();
    persist(&dir, &job).unwrap();
    let recovered = worker.reconcile("test").unwrap();
    assert_eq!(recovered.state, State::Failed);
    assert!(!recovered.charged);
    let receipt: Receipt = serde_json::from_slice(
        &dir.read(Path::new("receipt.incomplete.json"), 1 << 20)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(receipt.result, State::Failed);
    assert_eq!(receipt.plan_digest, plan.digest);
    assert!(worker.receipt("test").is_err());
}

#[test] // T55
fn source_links_resolve_from_pinned_text_without_following_host_paths() {
    fn link(path: &str, target: &str) -> ManifestEntry {
        ManifestEntry {
            path: format!("source/{path}"),
            bytes: target.len() as u64,
            sha256: None,
            symlink: Some(target.into()),
        }
    }
    validate_source_links(&[link("python/template", "../shared/generated.h")]).unwrap();
    assert!(validate_source_links(&[link("outside", "/home/me/manual")]).is_err());
    assert!(
        validate_source_links(&[link("a/x", ".."), link("a/y", "x/../outside")])
            .unwrap_err()
            .to_string()
            .contains("source_symlink_escape")
    );
    assert!(
        validate_source_links(&[link("one", "two"), link("two", "one")])
            .unwrap_err()
            .to_string()
            .contains("source_symlink_cycle")
    );
}

#[test] // T55
fn installer_reports_are_reconciled_in_numeric_operation_order() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("receipt");
    let dir = safe_fs::Directory::create(&path).unwrap();
    dir.create_dir(Path::new("reports")).unwrap();
    let mut receipt = Receipt {
        schema_version: 1,
        operation_id: "test".into(),
        spec_digest: "a".repeat(64),
        plan_digest: "b".repeat(64),
        lock_digest: None,
        mode: Mode::Standard,
        limits: job(&path).limits,
        warnings: Vec::new(),
        inputs: Vec::new(),
        installed_packages: Vec::new(),
        toolchain: BTreeMap::new(),
        manifest: Vec::new(),
        build_log_sha256: digest(b""),
        build_log_truncated: false,
        result: State::Building,
        settings: BTreeMap::new(),
    };
    for number in [2, 10] {
        let origin = if number == 2 {
            format!(
                "https://example.invalid/linked.whl#sha256={}",
                "a".repeat(64)
            )
        } else {
            "https://example.invalid/unattributed.whl".into()
        };
        let value = serde_json::json!({"install":[{"metadata":{"name":"vllm","version":number.to_string()},"download_info":{
            "url":origin,"archive_info":{"hashes":{"sha256":"a".repeat(64)}}
        }}]});
        dir.write(
            Path::new(&format!("reports/{number}.json")),
            &serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }
    inspect_reports(&dir, &mut receipt).unwrap();
    assert_eq!(receipt.installed_packages.len(), 1);
    assert_eq!(receipt.installed_packages[0].version, "10");
    assert_eq!(receipt.inputs.len(), 2);
    let supplied = receipt
        .inputs
        .iter()
        .find(|input| input.origin.contains("linked"))
        .unwrap();
    assert_eq!(
        supplied.expected_sha256.as_deref(),
        Some("a".repeat(64).as_str())
    );
    let unknown = receipt
        .inputs
        .iter()
        .find(|input| input.origin.contains("unattributed"))
        .unwrap();
    assert!(unknown.expected_sha256.is_none());
    assert!(unknown.hash_coverage.contains("provenance unknown"));
    assert_eq!(unknown.observed_sha256, "a".repeat(64));
}

#[test] // T55
fn uncertain_and_charged_installations_refuse_uninstall() {
    let home = tempfile::tempdir().unwrap();
    let worker = worker(home.path());
    let root = root(&worker.host).unwrap();
    root.create_dir(Path::new("test")).unwrap();
    let path = worker.host.install_root.join("test");
    let dir = safe_fs::Directory::open(&path).unwrap();
    let mut record = job(&path);
    for (state, charged) in [(State::OutcomeUnknown, false), (State::Failed, true)] {
        record.state = state;
        record.charged = charged;
        persist(&dir, &record).unwrap();
        assert!(worker
            .uninstall_preview("test", &Usage::default())
            .unwrap_err()
            .to_string()
            .contains("installation_in_use"));
    }
}

#[test] // T55
fn exact_patch_context_rejects_existing_context_at_a_different_offset() {
    let home = tempfile::tempdir().unwrap();
    let dir = safe_fs::Directory::create(&home.path().join("job")).unwrap();
    dir.create_dir(Path::new("source")).unwrap();
    dir.write(Path::new("source/message.txt"), b"padding\nbefore\n")
        .unwrap();
    let bytes = b"diff --git a/message.txt b/message.txt\n--- a/message.txt\n+++ b/message.txt\n@@ -1 +1 @@\n-before\n+after\n".to_vec();
    let patch = spec::VerifiedPatch {
        declaration: spec::Patch {
            path: "change.diff".into(),
            strip: 1,
            sha256: digest(&bytes),
        },
        bytes,
        targets: vec!["message.txt".into()],
    };
    assert_eq!(
        verify_patch_context(&dir, &patch).unwrap_err().to_string(),
        "patch_context_mismatch"
    );
}

#[test] // T55
fn final_metadata_requires_every_declared_build_package_pin() {
    let home = tempfile::tempdir().unwrap();
    let dir = safe_fs::Directory::create(&home.path().join("job")).unwrap();
    let document = spec::parse(&serde_json::json!({
        "kind":"engine_install","schema_version":1,"engine":"vllm",
        "platform":{"os":"linux","arch":std::env::consts::ARCH},
        "python":{"version":"3.12.1"},
        "package":{"name":"vllm","version":"0.0.1","index":"primary"},
        "package_indexes":[{"id":"primary","url":"https://example.invalid/simple"}],
        "build":{"backend":"python_wheel","packages":[{"name":"build-tool","version":"1.0","index":"primary"}],
        "limits":{"memory":"64MiB","swap":"0GiB","cpus":1,"timeout":"5s","disk":"16MiB"}}
    }).to_string()).unwrap();
    let worker = worker(home.path());
    let verified = VerifiedSpec {
        document,
        patches: Vec::new(),
        lock: None,
        spec_digest: "a".repeat(64),
    };
    let mut host = worker.host.clone();
    host.python = Some(spec::PythonAvailable {
        executable: "/usr/bin/python3".into(),
        version: "3.12.1".into(),
    });
    let plan = spec::preview(&verified, &host).unwrap();
    let mut receipt = empty_receipt(&plan, &job(&home.path().join("job")));
    let engine = Path::new("venv/lib/python3.12/site-packages/vllm-0.0.1.dist-info/METADATA");
    dir.create_dir(engine.parent().unwrap()).unwrap();
    dir.write(engine, b"Name: vllm\nVersion: 0.0.1\n").unwrap();
    receipt.manifest = dir.entries_under(Path::new("venv"), false, false).unwrap();
    assert!(
        inspect_distribution_metadata(&dir, &verified.document, &mut receipt)
            .unwrap_err()
            .to_string()
            .contains("declared_build_package_missing: build-tool")
    );
    let build = Path::new("venv/lib/python3.12/site-packages/build_tool-1.0.dist-info/METADATA");
    dir.create_dir(build.parent().unwrap()).unwrap();
    dir.write(build, b"Name: build-tool\nVersion: 2.0\n")
        .unwrap();
    receipt.manifest = dir.entries_under(Path::new("venv"), false, false).unwrap();
    assert!(
        inspect_distribution_metadata(&dir, &verified.document, &mut receipt)
            .unwrap_err()
            .to_string()
            .contains("declared_build_package_version_mismatch: build-tool")
    );
    dir.write(build, b"Name: build-tool\nVersion: 1.0\n")
        .unwrap();
    inspect_distribution_metadata(&dir, &verified.document, &mut receipt).unwrap();
}

#[test] // T55
fn patches_with_overlapping_suffixes_are_checked_by_declared_index() {
    let home = tempfile::tempdir().unwrap();
    let dir = safe_fs::Directory::create(&home.path().join("job")).unwrap();
    dir.create_dir(Path::new("source")).unwrap();
    dir.write(Path::new("source/first"), b"after\n").unwrap();
    dir.write(Path::new("source/second"), b"before\n").unwrap();
    let document = spec::parse(&serde_json::json!({
        "kind":"engine_install","schema_version":1,"engine":"tensorfold",
        "platform":{"os":"linux","arch":std::env::consts::ARCH},
        "archive":{"url":"https://example.invalid/archive.tar","bytes":3},
        "build":{"backend":"native_archive","limits":{"memory":"64MiB","swap":"0GiB","cpus":1,"timeout":"5s","disk":"16MiB"}}
    }).to_string()).unwrap();
    let patches = [("a.diff", "first"), ("sub/a.diff", "second")].into_iter()
        .map(|(path, target)| {
            let bytes = format!("diff --git a/{target} b/{target}\n--- a/{target}\n+++ b/{target}\n@@ -1 +1 @@\n-before\n+after\n").into_bytes();
            spec::VerifiedPatch {
                declaration: spec::Patch { path: path.into(), strip: 1, sha256: digest(&bytes) },
                bytes, targets: vec![target.into()],
            }
        }).collect();
    let verified = VerifiedSpec {
        document,
        patches,
        lock: None,
        spec_digest: "a".repeat(64),
    };
    inspect_patch_context(&dir, &verified, 1).unwrap();
    assert!(inspect_patch_context(&dir, &verified, 0).is_err());
}

#[test] // T55
fn a_crash_before_any_job_record_is_inspectable_and_never_adopted() {
    let home = tempfile::tempdir().unwrap();
    let worker = worker(home.path());
    let root = root(&worker.host).unwrap();
    root.create_dir(Path::new("test")).unwrap();
    let path = worker.host.install_root.join("test");
    let record = worker.reconcile("test").unwrap();
    assert_eq!(record.state, State::OutcomeUnknown);
    assert!(record.charged);
    assert_eq!(record.error.as_deref(), Some("installation_record_unknown"));
    assert!(path.is_dir());
    assert_eq!(std::fs::read_dir(&path).unwrap().count(), 0);
    let dir = safe_fs::Directory::open(&path).unwrap();
    let mut invalid = job(&path);
    invalid.schema_version = 2;
    persist(&dir, &invalid).unwrap();
    assert_eq!(
        worker.reconcile("test").unwrap().error.as_deref(),
        Some("installation_record_unknown")
    );
    assert_eq!(
        serde_json::from_slice::<Job>(&dir.read(Path::new("job.json"), 1 << 20).unwrap())
            .unwrap()
            .schema_version,
        2
    );
}

#[tokio::test] // T55
async fn cancellation_wait_for_a_wedged_owner_is_bounded() {
    let home = tempfile::tempdir().unwrap();
    let worker = worker(home.path());
    let root = root(&worker.host).unwrap();
    root.create_dir(Path::new("test")).unwrap();
    let path = worker.host.install_root.join("test");
    let dir = safe_fs::Directory::open(&path).unwrap();
    dir.write(Path::new(".lock"), b"").unwrap();
    persist(&dir, &job(&path)).unwrap();
    let _owner_lock = Lock::acquire(&dir, Path::new(".lock"), false)
        .unwrap()
        .unwrap();
    let started = Instant::now();
    let result = worker.cancel("test").await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(4));
    assert_eq!(result.error.as_deref(), Some("cancellation_pending_owner"));
    assert!(result.charged);
    assert!(dir.open_file(Path::new("cancel.request")).is_ok());
}

#[test] // T55
fn a_reused_process_identity_is_never_signalled_or_cleaned_up() {
    use std::os::unix::process::CommandExt;
    let home = tempfile::tempdir().unwrap();
    let worker = worker(home.path());
    let root = root(&worker.host).unwrap();
    root.create_dir(Path::new("test")).unwrap();
    let path = worker.host.install_root.join("test");
    let dir = safe_fs::Directory::open(&path).unwrap();
    dir.write(Path::new(".lock"), b"").unwrap();
    dir.create_dir(Path::new("source")).unwrap();
    dir.write(Path::new("source/keep"), b"still owned by a live group")
        .unwrap();
    let mut child = std::process::Command::new("/usr/bin/sleep")
        .arg("5")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut record = job(&path);
    record.owner.start_ticks = record.owner.start_ticks.wrapping_add(1);
    let mut identity = process::Identity::read(child.id()).unwrap();
    identity.start_ticks = identity.start_ticks.wrapping_add(1);
    record.process = Some(identity);
    persist(&dir, &record).unwrap();
    let reconciled = worker.reconcile("test").unwrap();
    let still_alive = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(still_alive);
    assert_eq!(reconciled.state, State::OutcomeUnknown);
    assert!(reconciled.charged);
    assert!(dir.open_file(Path::new("source/keep")).is_ok());
}
