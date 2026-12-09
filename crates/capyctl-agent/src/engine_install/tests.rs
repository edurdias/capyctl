//! T57: leaf-worker ownership and confinement evidence, always temporary/offline.
use super::*;

const OBSERVATION: ResourceObservation = ResourceObservation {
    memory_total: 64 << 30,
    memory_available: 64 << 30,
    disk_available: 64 << 30,
};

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
        command: None,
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
    .with_observation(OBSERVATION)
}

#[test] // T57: completed operations cannot retain busy consent through fork copies.
fn operation_lock_outlives_blocking_leases_but_not_inherited_descriptors() {
    let home = tempfile::tempdir().unwrap();
    let dir = safe_fs::Directory::create(&home.path().join("operation")).unwrap();
    let name = Path::new(".lock");
    dir.write(name, b"").unwrap();
    let lock = Lock::acquire(&dir, name, true).unwrap().unwrap();
    let lease = lock.0.clone();
    // dup and fork retain the same kernel open-file description.
    let inherited = lease.try_clone().unwrap();
    drop(lock);
    assert!(Lock::acquire(&dir, name, true).unwrap().is_none());
    drop(lease);
    let next = Lock::acquire(&dir, name, true)
        .unwrap()
        .expect("the finished owner releases admission despite an inherited descriptor");
    drop(inherited);
    assert!(
        Lock::acquire(&dir, name, true).unwrap().is_none(),
        "closing an old inherited descriptor must not release the next owner's lock"
    );
    drop(next);
}
#[test] // T57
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
#[tokio::test] // T57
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
        lease: None,
        deadline: Instant::now() + Duration::from_secs(5),
        scope: None,
        log: Vec::new(),
        last_output: Vec::new(),
    };
    runner
        .run(
            CommandPhase::Build,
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
#[tokio::test] // T57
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
        lease: None,
        deadline: Instant::now() + Duration::from_secs(5),
        scope: Some(scope.path.clone()),
        log: Vec::new(),
        last_output: Vec::new(),
    };
    let result = runner
        .run(
            CommandPhase::Build,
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
#[tokio::test] // T57
#[ignore = "requires delegated cgroup-v2 controllers, cgroup.kill and offline filesystem/network confinement; run explicitly on a delegated host"]
async fn strict_scope_denies_network_and_outside_writes() {
    let parent = limits::delegated_parent()
        .expect("required delegated cgroup-v2 controllers and cgroup.kill unavailable");
    assert!(
        inputs::sandbox_available().await,
        "offline filesystem/network confinement unavailable"
    );
    // Keep the fixture outside `/tmp`, where bwrap mounts a private tmpfs.
    let home = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = home.path().join("test");
    let dir = safe_fs::Directory::create(&path).unwrap();
    dir.create_dir(Path::new("home")).unwrap();
    let outside = home.path().join("outside");
    std::fs::write(&outside, b"canary").unwrap();
    let readonly_journal = path.join("journal.json");
    let mut job = job(&path);
    let scope =
        limits::Scope::create(&parent, &ulid::Ulid::new().to_string(), &job.limits).unwrap();
    let network = std::fs::read_link("/proc/self/ns/net").unwrap();
    let code = format!(
        "import os,socket\n\
assert os.readlink('/proc/self/ns/net') != {:?}, 'host network namespace exposed'\n\
assert [name for _,name in socket.if_nameindex()] == ['lo']\n\
for forbidden in [{:?}, {:?}]:\n\
\x20try:\n\
\x20\x20open(forbidden,'w').write('changed')\n\
\x20\x20raise AssertionError('forbidden write permitted: ' + forbidden)\n\
\x20except OSError:\n\
\x20\x20pass",
        network.to_str().unwrap(),
        outside.to_str().unwrap(),
        readonly_journal.to_str().unwrap(),
    );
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
        lease: None,
        deadline: Instant::now() + Duration::from_secs(5),
        scope: Some(scope.path.clone()),
        log: Vec::new(),
        last_output: Vec::new(),
    };
    let res = runner
        .run(
            CommandPhase::Build,
            &invocation.argv,
            &invocation.cwd,
            &invocation.env,
        )
        .await;
    if let Err(err) = res {
        panic!("err={err} log={}", String::from_utf8_lossy(&runner.log));
    }
    assert_eq!(std::fs::read(outside).unwrap(), b"canary");
}

#[test] // T57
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
    verify_patch_context(&dir, &patch, &mut PatchBudget::default(), &|| Ok(())).unwrap();
    dir.write(Path::new("source/message.txt"), b"-- before\r\nlast\r\n")
        .unwrap();
    assert!(
        verify_patch_context(&dir, &patch, &mut PatchBudget::default(), &|| Ok(()))
            .unwrap_err()
            .to_string()
            .contains("patch_context_mismatch")
    );
}

#[test] // T57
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

#[test] // T57
fn source_links_resolve_from_pinned_text_without_following_host_paths() {
    fn link(path: &str, target: &str) -> ManifestEntry {
        ManifestEntry {
            path: format!("source/{path}"),
            bytes: target.len() as u64,
            sha256: None,
            symlink: Some(target.into()),
        }
    }
    validate_source_links(&[link("python/template", "../shared/generated.h")], &|| {
        Ok(())
    })
    .unwrap();
    assert!(validate_source_links(&[link("outside", "/home/me/manual")], &|| Ok(())).is_err());
    assert!(validate_source_links(
        &[link("a/x", ".."), link("a/y", "x/../outside")],
        &|| Ok(())
    )
    .unwrap_err()
    .to_string()
    .contains("source_symlink_escape"));
    assert!(
        validate_source_links(&[link("one", "two"), link("two", "one")], &|| Ok(()))
            .unwrap_err()
            .to_string()
            .contains("source_symlink_cycle")
    );
}

#[test] // T57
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

#[test] // T57
fn uninstall_distinguishes_usage_from_a_contended_worker_lock() {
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
    record.state = State::Failed;
    record.charged = false;
    persist(&dir, &record).unwrap();
    let lock_path = Path::new(".lock");
    dir.write(lock_path, b"").unwrap();
    let usage = Usage::default();
    let plan = worker.uninstall_preview("test", &usage).unwrap();
    let held = Lock::acquire(&dir, lock_path, true).unwrap().unwrap();
    let error = worker.uninstall("test", &plan.digest, &usage).unwrap_err();
    assert_eq!(error.to_string(), "operation_busy");
    drop(held);
    worker.uninstall("test", &plan.digest, &usage).unwrap();
    assert!(root.absent(Path::new("test")).unwrap());
}

#[test] // T57: a receipt above the former uninstall ceiling remains removable.
fn large_recorded_installation_can_be_previewed_and_removed() {
    use std::os::unix::fs::symlink;
    let home = tempfile::tempdir().unwrap();
    let worker = worker(home.path());
    let root = root(&worker.host).unwrap();
    root.create_dir(Path::new("test")).unwrap();
    let path = worker.host.install_root.join("test");
    let dir = safe_fs::Directory::open(&path).unwrap();
    dir.write(Path::new(".lock"), b"").unwrap();
    dir.create_dir(Path::new("venv")).unwrap();
    let venv = path.join("venv");
    let outside = home.path().join("keep");
    std::fs::write(&outside, b"unrelated").unwrap();
    symlink(&outside, venv.join("link")).unwrap();
    for i in 0..100_001 {
        std::fs::File::create(venv.join(i.to_string())).unwrap();
    }
    let mut installed = job(&path);
    installed.state = State::Installed;
    installed.charged = false;
    persist(&dir, &installed).unwrap();
    let receipt = Receipt {
        schema_version: 1,
        operation_id: installed.operation_id.clone(),
        spec_digest: installed.spec_digest.clone(),
        plan_digest: installed.plan_digest.clone(),
        lock_digest: None,
        mode: Mode::Standard,
        limits: installed.limits.clone(),
        warnings: vec![],
        inputs: vec![],
        installed_packages: vec![],
        toolchain: BTreeMap::new(),
        manifest: dir.entries_under(Path::new("venv"), false, true).unwrap(),
        build_log_sha256: digest(b""),
        build_log_truncated: false,
        result: State::Installed,
        settings: BTreeMap::new(),
    };
    dir.write(
        Path::new("receipt.complete.json"),
        &serde_json::to_vec(&receipt).unwrap(),
    )
    .unwrap();
    drop(receipt);
    let usage = Usage::default();
    let plan = worker.uninstall_preview("test", &usage).unwrap();
    worker.uninstall("test", &plan.digest, &usage).unwrap();
    assert!(!path.exists());
    assert_eq!(std::fs::read(outside).unwrap(), b"unrelated");
}

#[test] // T57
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
        verify_patch_context(&dir, &patch, &mut PatchBudget::default(), &|| Ok(()))
            .unwrap_err()
            .to_string(),
        "patch_context_mismatch"
    );
}

#[test] // T57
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

#[test] // T57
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
    verify_patch_context(
        &dir,
        &verified.patches[1],
        &mut PatchBudget::default(),
        &|| Ok(()),
    )
    .unwrap();
    assert!(verify_patch_context(
        &dir,
        &verified.patches[0],
        &mut PatchBudget::default(),
        &|| Ok(())
    )
    .is_err());
}

#[test] // T57
fn a_crash_before_any_job_record_is_inspectable_and_never_adopted() {
    let home = tempfile::tempdir().unwrap();
    let worker = worker(home.path());
    let assert_absent = || {
        let usage = Usage::default();
        let preview = worker.uninstall_preview("test", &usage).unwrap_err();
        assert_eq!(preview.to_string(), "operation_not_found");
        let confirm = worker
            .uninstall("test", &"b".repeat(64), &usage)
            .unwrap_err();
        assert_eq!(confirm.to_string(), "operation_not_found");
    };
    assert_absent();
    assert!(!worker.host.install_root.exists());
    let root = root(&worker.host).unwrap();
    assert_absent();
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

#[tokio::test] // T57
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

#[test] // T57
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

#[derive(Default)]
struct NoNetworkInputs(std::sync::atomic::AtomicUsize);
#[async_trait::async_trait]
impl InputProvider for NoNetworkInputs {
    async fn artifact(&self, _: &str, _: &Path, _: u64) -> Result<()> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(Error::refuse("unexpected_artifact_request"))
    }
    async fn source_bundle(&self, _: &str, _: &str, _: &Path, _: u64) -> Result<bool> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(Error::refuse("unexpected_source_request"))
    }
}

#[test] // T57 / ADR 0044 §2: curloptResolve exists starting at Git 2.37.
fn git_address_pinning_requires_a_measured_supported_version() {
    for version in ["2.37.0", "2.37.5.windows.1", "2.48.1", "3.0.0"] {
        require_pinned_git(&format!("git version {version}")).unwrap();
    }
    for version in ["1.99.0", "2.36.9", "2.34.1.ubuntu.1"] {
        let error = require_pinned_git(&format!("git version {version}"))
            .unwrap_err()
            .to_string();
        assert!(error.starts_with("git_version_unsupported: found Git "));
        assert!(error.ends_with("; source staging requires Git >= 2.37.0"));
    }
    assert_eq!(
        require_pinned_git("untrusted output\n/home/me/private")
            .unwrap_err()
            .to_string(),
        "git_version_unsupported: found Git unknown; source staging requires Git >= 2.37.0"
    );
}

#[tokio::test] // T57: even an undeclared Git is measured before any source/artifact provider.
async fn old_trusted_git_refuses_before_any_fetch_download_or_staging() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let mut worker = worker(home.path());
    let tools = home.path().join("trusted-tools");
    std::fs::create_dir(&tools).unwrap();
    std::fs::set_permissions(&tools, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(tools.join("git"),
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$0.calls\"\n[ \"$#\" = 1 ] && [ \"$1\" = --version ] || exit 91\n[ -z \"${GIT_CONFIG_COUNT+x}\" ] && [ -z \"${PIP_INDEX_URL+x}\" ] || exit 92\nprintf 'git version 2.34.1\\n'\n"
    ).unwrap();
    std::fs::set_permissions(tools.join("git"), std::fs::Permissions::from_mode(0o700)).unwrap();
    worker.host.tool_directories = vec![tools.clone()];
    let inputs = Arc::new(NoNetworkInputs::default());
    worker.inputs = inputs.clone();
    let value = serde_json::json!({
        "kind":"engine_install","schema_version":1,"engine":"vllm",
        "platform":worker.host.platform,
        "source":{"git":"https://example.invalid/source.git","commit":"a".repeat(40)},
        "build":{"backend":"cmake","tools":[{"name":"cmake","version":"3.25.0"}],
            "cmake":{"build_type":"Release"},
            "limits":{"memory":"64MiB","swap":"0GiB","cpus":1,"timeout":"5s","disk":"16MiB","processes":32}}
    });
    let file = home.path().join("engine.yaml");
    std::fs::write(&file, value.to_string()).unwrap();
    let verified = spec::load(&file).unwrap();
    assert!(!verified
        .document
        .build
        .tools
        .iter()
        .any(|tool| tool.name == spec::ToolName::Git));
    let host = worker.host_facts().await.unwrap();
    let plan = spec::preview_for_operation(&verified, &host, "oldgit").unwrap();
    // T57 / ADR 0044 §4: receipt build settings keep the locked tool PATH,
    // rather than accidentally copying the source-only trusted Git PATH.
    let mut split_paths = plan.clone();
    let build_path = format!(
        "{}/tools/payload/bin:{}",
        plan.destination.display(),
        plan.invocations[0].env["PATH"]
    );
    split_paths
        .invocations
        .iter_mut()
        .find(|invocation| invocation.argv[0] != "git")
        .unwrap()
        .env
        .insert("PATH".into(), build_path.clone());
    assert_eq!(
        empty_receipt(&split_paths, &job(&plan.destination)).settings["PATH"],
        build_path
    );
    let trusted_git_path = source_git_env(&split_paths).unwrap()["PATH"].clone();
    let non_git = split_paths
        .invocations
        .iter()
        .position(|invocation| invocation.argv[0] != "git")
        .unwrap();
    split_paths.invocations.swap(0, non_git);
    assert_ne!(split_paths.invocations[0].env["PATH"], trusted_git_path);
    assert_eq!(
        source_git_env(&split_paths).unwrap()["PATH"],
        trusted_git_path
    );
    let (result, completion) = worker
        .install_with_completion("oldgit", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert!(completion.is_none());
    assert_eq!(result.state, State::Failed);
    assert_eq!(
        result.error.as_deref(),
        Some("git_version_unsupported: found Git 2.34.1; source staging requires Git >= 2.37.0")
    );
    assert_eq!(inputs.0.load(Ordering::Relaxed), 0);
    assert_eq!(
        std::fs::read_to_string(tools.join("git.calls")).unwrap(),
        "--version\n"
    );
    for name in [
        "downloads",
        "source",
        "fetch-source",
        "patches",
        "home",
        "tmp",
        "cache",
        "wheels",
    ] {
        assert!(
            !result.directory.join(name).exists(),
            "{name} was staged before the Git gate"
        );
    }
}

#[tokio::test] // T57: package-only/artifact/source plans screen every actual pip index.
async fn every_pip_index_is_screened_independently_of_artifact_and_source() {
    let home = tempfile::tempdir().unwrap();
    let mut worker = worker(home.path());
    worker.host.python = Some(spec::PythonAvailable {
        executable: "/usr/bin/python3".into(),
        version: "3.12.0".into(),
    });
    let inputs = Arc::new(NoNetworkInputs::default());
    worker.inputs = inputs.clone();
    for (number, artifact, source) in [(0, false, false), (1, true, false), (2, true, true)] {
        let mut value = serde_json::json!({
            "kind":"engine_install","schema_version":1,"engine":"vllm","platform":worker.host.platform,
            "python":{"version":"3.12.0"},
            "package":{"name":"vllm","version":"0.0.1","index":"primary"},
            "package_indexes":[
                {"id":"primary","url":"https://93.184.216.34/simple"},
                {"id":"secondary","url":"https://1.1.1.1/simple"}
            ],
            "build":{"backend":"python_wheel","limits":{
                "memory":"64MiB","swap":"0GiB","cpus":1,"timeout":"5s","disk":"16MiB","processes":32}}
        });
        let payload = serde_json::json!({
            "url":"https://example.invalid/payload.whl","bytes":3,"sha256":"a".repeat(64)
        });
        if artifact {
            value["package"]["artifact"] = payload.clone();
        }
        if source {
            value.as_object_mut().unwrap().remove("package");
            value["source"] = serde_json::json!({
                "git":"https://example.invalid/source.git","commit":"a".repeat(40)
            });
            value["build"]["packages"] = serde_json::json!([{
                "name":"build","version":"1.2.3","index":"secondary","artifact":payload
            }]);
        }
        let file = home.path().join("engine.yaml");
        std::fs::write(&file, value.to_string()).unwrap();
        let verified = spec::load(&file).unwrap();
        let plan = spec::preview_for_operation(&verified, &worker.host, "indexes").unwrap();
        let indexes = pip_index_urls(&plan.invocations).unwrap();
        assert_eq!(indexes.len(), if source { 2 } else { 1 });
        for (index_number, index) in indexes.into_iter().enumerate() {
            // Leave artifact/source metadata unchanged: screening follows argv.
            let mut tested = plan.clone();
            for invocation in &mut tested.invocations {
                for argument in &mut invocation.argv {
                    if argument == index {
                        *argument = "https://127.0.0.1/simple".into();
                    }
                }
            }
            let path = home.path().join(format!("case-{number}-{index_number}"));
            let dir = safe_fs::Directory::create(&path).unwrap();
            let mut record = job(&path);
            let mut runner = process::Runner {
                job: &mut record,
                dir: &dir,
                cancel: Arc::new(AtomicBool::new(false)),
                lease: None,
                deadline: Instant::now() + Duration::from_secs(5),
                scope: None,
                log: Vec::new(),
                last_output: Vec::new(),
            };
            let error = worker
                .execute(&verified, &tested, &mut runner)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("non-public origin requires explicit host mirror policy"),
                "{error}"
            );
            assert_eq!(inputs.0.load(Ordering::Relaxed), 0);
            assert!(!path.join("downloads").exists());
            assert!(runner.log.is_empty());
        }
    }
}

#[test] // T57: tiny thresholds cover both repeated-header and cumulative job work.
fn runtime_patch_inspection_has_per_patch_and_per_job_byte_budgets() {
    let home = tempfile::tempdir().unwrap();
    let dir = safe_fs::Directory::create(&home.path().join("job")).unwrap();
    dir.create_dir(Path::new("source")).unwrap();
    dir.write(Path::new("source/message"), b"before\n").unwrap();
    let bytes = b"diff --git a/message b/message\n--- a/message\n+++ b/message\n@@ -1 +1 @@\n-before\n+after\n".to_vec();
    let patch = spec::VerifiedPatch {
        declaration: spec::Patch {
            path: "change.diff".into(),
            strip: 1,
            sha256: digest(&bytes),
        },
        bytes,
        targets: vec!["message".into()],
    };
    let inspected = patch.bytes.len() as u64 + 7;
    let mut per_patch = PatchBudget {
        remaining: inspected * 3,
        per_patch: inspected - 1,
    };
    assert_eq!(
        verify_patch_context(&dir, &patch, &mut per_patch, &|| Ok(()))
            .unwrap_err()
            .to_string(),
        "patch_inspection_limit"
    );
    let mut cumulative = PatchBudget {
        remaining: inspected * 2 - 1,
        per_patch: inspected,
    };
    verify_patch_context(&dir, &patch, &mut cumulative, &|| Ok(())).unwrap();
    assert_eq!(
        verify_patch_context(&dir, &patch, &mut cumulative, &|| Ok(()))
            .unwrap_err()
            .to_string(),
        "patch_inspection_limit"
    );
    let mut repeated = patch.clone();
    repeated.bytes.extend_from_slice(&patch.bytes);
    let mut budget = PatchBudget {
        remaining: u64::MAX,
        per_patch: repeated.bytes.len() as u64 + 7,
    };
    assert_eq!(
        verify_patch_context(&dir, &repeated, &mut budget, &|| Ok(()))
            .unwrap_err()
            .to_string(),
        "patch_inspection_limit"
    );
    for reason in ["cancelled", "timeout"] {
        let calls = std::cell::Cell::new(0);
        let result = verify_patch_context(&dir, &patch, &mut PatchBudget::default(), &|| {
            calls.set(calls.get() + 1);
            if calls.get() == 7 {
                Err(std::io::Error::other(reason))
            } else {
                Ok(())
            }
        });
        assert!(result.unwrap_err().to_string().ends_with(reason));
        assert_eq!(calls.get(), 7);
    }
}

#[tokio::test] // T57: dropping an async owner cannot unlock an active blocking writer.
async fn aborted_async_phase_retains_ownership_until_blocking_work_stops() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("job");
    let dir = safe_fs::Directory::create(&path).unwrap();
    dir.write(Path::new(".lock"), b"").unwrap();
    let lock = Lock::acquire(&dir, Path::new(".lock"), false)
        .unwrap()
        .unwrap();
    let lease = lock.0.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let task_cancel = cancel.clone();
    let task_path = path.clone();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (finished_tx, finished_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let directory = safe_fs::Directory::open(&task_path).unwrap();
        let mut record = job(&task_path);
        let runner = process::Runner {
            job: &mut record,
            dir: &directory,
            cancel: task_cancel,
            lease: Some(lease),
            deadline: Instant::now() + Duration::from_secs(5),
            scope: None,
            log: Vec::new(),
            last_output: Vec::new(),
        };
        runner
            .blocking(move |control| {
                started_tx.send(()).unwrap();
                release_rx.blocking_recv().unwrap();
                let result = control.check().map_err(Error::from).and_then(|()| {
                    control
                        .dir
                        .write(Path::new("late-output"), b"must not be written")?;
                    Ok(())
                });
                finished_tx.send(()).unwrap();
                result
            })
            .await
    });
    drop(lock);
    started_rx.await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(Lock::acquire(&dir, Path::new(".lock"), true)
        .unwrap()
        .is_none());
    cancel.store(true, Ordering::Release);
    release_tx.send(()).unwrap();
    finished_rx.await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if Lock::acquire(&dir, Path::new(".lock"), true)
            .unwrap()
            .is_some()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "blocking work retained its lock after stopping"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(!path.join("late-output").exists());
}

#[test] // T57: completion hashes stream canonical bytes and poll cancellation.
fn manifest_digest_streams_without_changing_identity_or_cancellation() {
    let entries = vec![
        safe_fs::Entry {
            path: "prefix/file".into(),
            bytes: 1,
            sha256: Some("a".repeat(64)),
            symlink: None,
        };
        2048
    ];
    let expected = digest(&serde_json::to_vec(&entries).unwrap());
    assert_eq!(manifest_digest(&entries, &|| Ok(())).unwrap(), expected);
    let checks = std::cell::Cell::new(0);
    let error = manifest_digest(&entries, &|| {
        checks.set(checks.get() + 1);
        if checks.get() > 1 {
            Err(std::io::Error::other("cancelled"))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert_eq!(error.to_string(), "installation I/O: cancelled");
    assert!(checks.get() > 1);
}
