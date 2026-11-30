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
                "print('token=fixture-sensitive-value'); print('x'*200000)".into(),
            ],
            &path,
            &BTreeMap::new(),
        )
        .await
        .unwrap();
    assert!(runner.log.len() <= 65536);
    assert!(!String::from_utf8_lossy(&runner.log).contains("fixture-sensitive-value"));
    assert!(String::from_utf8_lossy(&runner.log).contains("[redacted]"));
}
#[tokio::test] // T55
async fn cgroup_oom_stops_only_the_install_worker() {
    let Some(parent) = limits::delegated_parent() else {
        eprintln!("SKIP T55 cgroup_oom_stops_only_the_install_worker: this account cannot create a cgroup-v2 scope with all required controllers");
        return;
    };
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
async fn strict_scope_denies_network_and_outside_writes() {
    let Some(parent) = limits::delegated_parent() else {
        eprintln!("SKIP T55 strict_scope_denies_network_and_outside_writes: this account cannot create a cgroup-v2 scope with all required controllers");
        return;
    };
    if !inputs::sandbox_available().await {
        eprintln!("SKIP T55 strict_scope_denies_network_and_outside_writes: offline filesystem/network confinement is unavailable to this account");
        return;
    }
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
        result: State::Building,
        settings: BTreeMap::new(),
    };
    for number in [2, 10] {
        let value = serde_json::json!({"install":[{"metadata":{"name":"vllm","version":number.to_string()},"download_info":{}}]});
        dir.write(
            Path::new(&format!("reports/{number}.json")),
            &serde_json::to_vec(&value).unwrap(),
        )
        .unwrap();
    }
    inspect_reports(&dir, &mut receipt).unwrap();
    assert_eq!(receipt.installed_packages.len(), 1);
    assert_eq!(receipt.installed_packages[0].version, "10");
}
