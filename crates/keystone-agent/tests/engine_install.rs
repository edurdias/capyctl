//! T57 / ADR 0044: offline worker evidence, not real-engine qualification.
#![cfg(target_os = "linux")]
use keystone_agent::engine_install::{
    Cancellation, LocalInputs, ResourceObservation, State, Usage, Worker,
};
use keystone_config::engine_install::{
    self as spec, HostFacts, Limits, Platform, PythonAvailable, VerifiedSpec,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::{path::Path, process::Command, sync::Arc, time::Duration};

const OBSERVATION: ResourceObservation = ResourceObservation {
    memory_total: 64 << 30,
    memory_available: 64 << 30,
    disk_available: 64 << 30,
};

fn command(program: &str, args: &[&str], cwd: &Path) -> String {
    let output = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{program}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}
fn python(root: &Path) -> (String, String) {
    let executable = command(
        "python3",
        &["-I", "-c", "import sys; print(sys.executable)"],
        root,
    );
    let version = command(
        &executable,
        &[
            "-I",
            "-c",
            "import sys; print('.'.join(map(str,sys.version_info[:3])))",
        ],
        root,
    );
    (executable, version)
}
struct Fixture {
    home: tempfile::TempDir,
    host: HostFacts,
    inputs: LocalInputs,
    value: Value,
}
impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let (executable, version) = python(home.path());
        let mut host = HostFacts {
            platform: Platform {
                os: "linux".into(),
                arch: std::env::consts::ARCH.into(),
            },
            python: Some(PythonAvailable {
                executable: executable.into(),
                version: version.clone(),
            }),
            policy: Limits {
                memory: 256 << 20,
                swap: 0,
                cpus: 2,
                timeout: 20,
                disk: 256 << 20,
                processes: 128,
            },
            cgroup_available: false,
            strict_sandbox_available: false,
            install_root: home.path().join("installs"),
            home: home.path().into(),
            tool_directories: Vec::new(),
            allowed_mirror_origins: Vec::new(),
        };
        host.tool_directories = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .filter_map(|path| path.canonicalize().ok())
            .filter(|path| {
                std::fs::metadata(path).is_ok_and(|metadata| {
                    metadata.is_dir()
                        && [0, unsafe { libc::geteuid() }].contains(&metadata.uid())
                        && metadata.mode() & 0o022 == 0
                })
            })
            .collect();
        // T57: prerequisites use an explicitly selected protected directory;
        // never relax host policy for an ambient group-writable PATH.
        let tool_bin = home.path().join("tool-bin");
        std::fs::create_dir(&tool_bin).unwrap();
        std::fs::set_permissions(&tool_bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        for program in ["cmake", "ninja"] {
            if let Some(executable) = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|directory| directory.join(program))
                .find(|path| path.is_file())
            {
                std::os::unix::fs::symlink(
                    executable.canonicalize().unwrap(),
                    tool_bin.join(program),
                )
                .unwrap();
            }
        }
        host.tool_directories.insert(0, tool_bin);
        std::fs::create_dir(home.path().join("canary")).unwrap();
        std::fs::write(home.path().join("canary/untouched"), b"preserve me").unwrap();
        // Numeric public fixture index: address screening requires no DNS and
        // local wheels have no dependencies, so pip never contacts this URL.
        let value = json!({"schema_version":1,"kind":"engine_install","engine":"vllm","platform":host.platform,"python":{"version":version},"package":{"name":"vllm","version":"0.0.1","index":"primary"},"package_indexes":[{"id":"primary","url":"https://93.184.216.34/simple"}],"build":{"backend":"python_wheel","limits":{"memory":"256MiB","swap":"0GiB","cpus":2,"timeout":"20s","disk":"256MiB","processes":128}}});
        Self {
            home,
            host,
            inputs: LocalInputs::default(),
            value,
        }
    }
    fn verified(&self) -> VerifiedSpec {
        let path = self.home.path().join("engine.yaml");
        std::fs::write(&path, self.value.to_string()).unwrap();
        spec::load(&path).unwrap()
    }
    fn worker(&mut self) -> Worker {
        Worker::new(
            self.host.clone(),
            Arc::new(std::mem::take(&mut self.inputs)),
            0,
            0,
        )
        .with_observation(OBSERVATION)
    }
    fn wheel(&mut self, hashed: bool) {
        let path = self.home.path().join("vllm-0.0.1-py3-none-any.whl");
        let code = "import zipfile,sys,hashlib,base64,csv,io\np=sys.argv[1]\nfiles={'vllm/__init__.py':'VERSION = \\\"0.0.1\\\"\\n'.replace('\\\\',''),'vllm-0.0.1.dist-info/METADATA':'Metadata-Version: 2.1\\nName: vllm\\nVersion: 0.0.1\\n','vllm-0.0.1.dist-info/WHEEL':'Wheel-Version: 1.0\\nGenerator: local-fixture\\nRoot-Is-Purelib: true\\nTag: py3-none-any\\n'}\nrows=[]\nwith zipfile.ZipFile(p,'w') as z:\n for name,text in files.items():\n  b=text.encode();z.writestr(name,b);rows.append([name,'sha256='+base64.urlsafe_b64encode(hashlib.sha256(b).digest()).decode().rstrip('='),str(len(b))])\n rows.append(['vllm-0.0.1.dist-info/RECORD','','']);s=io.StringIO();csv.writer(s).writerows(rows);z.writestr('vllm-0.0.1.dist-info/RECORD',s.getvalue())\n";
        command(
            self.host
                .python
                .as_ref()
                .unwrap()
                .executable
                .to_str()
                .unwrap(),
            &["-I", "-c", code, path.to_str().unwrap()],
            self.home.path(),
        );
        let bytes = std::fs::read(&path).unwrap();
        let origin = "https://example.invalid/vllm-0.0.1-py3-none-any.whl";
        self.value["package"]["artifact"] = json!({"url":origin,"bytes":bytes.len(),"sha256":if hashed { Some(hex::encode(Sha256::digest(&bytes))) } else { None }});
        self.inputs.artifacts.insert(origin.into(), path);
    }
    fn source(&mut self, delay: bool, environment: bool) {
        let source = self.home.path().join("fixture-source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("message.txt"), "before\n").unwrap();
        std::fs::write(source.join("main.c"), "#include <stdio.h>\n#include \"config.h\"\nint main(void) { puts(MESSAGE); return 0; }\n").unwrap();
        std::fs::write(
            source.join("config.h.in"),
            "#define MESSAGE \"@MESSAGE@\"\n",
        )
        .unwrap();
        std::os::unix::fs::symlink("config.h.in", source.join("template-link")).unwrap();
        let mut cmake = "cmake_minimum_required(VERSION 3.16)\nproject(tiny C)\nfile(APPEND \"${CMAKE_CURRENT_SOURCE_DIR}/build-count\" \"build\\n\")\n".to_owned();
        if environment {
            let check = "import os; assert all(k not in os.environ for k in ['PYTHONPATH','PIP_INDEX_URL','PIP_EXTRA_INDEX_URL','AWS_SECRET_ACCESS_KEY','LD_PRELOAD']); assert os.environ['MAX_JOBS'] == '2'; assert os.environ['NVCC_THREADS'] == '1'";
            cmake += &format!(
                "execute_process(COMMAND \"{}\" -I -c \"{}\" COMMAND_ERROR_IS_FATAL ANY)\n",
                self.host.python.as_ref().unwrap().executable.display(),
                check
            );
        }
        if delay {
            cmake += &format!(
                "execute_process(COMMAND \"{}\" -I -c [=[import sys,time\nfrom pathlib import Path\np=Path(sys.argv[1]); (p/'helper-ready').touch()\nfor _ in range(200):\n if (p/'helper-release').exists(): break\n time.sleep(0.05)]=] \"${{CMAKE_CURRENT_SOURCE_DIR}}\")\n",
                self.host.python.as_ref().unwrap().executable.display()
            );
        }
        cmake += "file(READ message.txt MESSAGE)\nstring(STRIP \"${MESSAGE}\" MESSAGE)\nconfigure_file(template-link config.h @ONLY)\nadd_executable(tiny main.c)\ntarget_include_directories(tiny PRIVATE \"${CMAKE_CURRENT_BINARY_DIR}\")\ninstall(TARGETS tiny RUNTIME DESTINATION bin)\ninstall(FILES message.txt DESTINATION share)\n";
        std::fs::write(source.join("CMakeLists.txt"), cmake).unwrap();
        command("git", &["init", "--quiet"], &source);
        command(
            "git",
            &[
                "add",
                "CMakeLists.txt",
                "message.txt",
                "main.c",
                "config.h.in",
                "template-link",
            ],
            &source,
        );
        command(
            "git",
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ],
            &source,
        );
        let commit = command("git", &["rev-parse", "HEAD"], &source);
        let bundle = self.home.path().join("source.bundle");
        command(
            "git",
            &["bundle", "create", bundle.to_str().unwrap(), "HEAD"],
            &source,
        );
        let patch = b"diff --git a/message.txt b/message.txt\n--- a/message.txt\n+++ b/message.txt\n@@ -1 +1 @@\n-before\n+after\n";
        std::fs::write(self.home.path().join("change.diff"), patch).unwrap();
        let version = command("cmake", &["--version"], self.home.path())
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .last()
            .unwrap()
            .to_owned();
        let origin = "https://example.invalid/tiny.git";
        self.value.as_object_mut().unwrap().remove("python");
        self.value.as_object_mut().unwrap().remove("package");
        self.value
            .as_object_mut()
            .unwrap()
            .remove("package_indexes");
        self.value["source"] = json!({"git":origin,"commit":commit});
        self.value["patches"] =
            json!([{"path":"change.diff","sha256":hex::encode(Sha256::digest(patch)),"strip":1}]);
        self.value["build"]["backend"] = json!("cmake");
        self.value["build"]["tools"] = json!([{"name":"cmake","version":version}]);
        self.value["build"]["cmake"] = json!({"build_type":"Release"});
        self.inputs
            .source_bundles
            .insert((origin.into(), commit), bundle);
    }
    fn canary(&self) {
        assert_eq!(
            std::fs::read(self.home.path().join("canary/untouched")).unwrap(),
            b"preserve me"
        );
        assert_eq!(
            std::fs::read_dir(self.home.path().join("canary"))
                .unwrap()
                .count(),
            1
        );
    }
}

#[tokio::test] // T57
async fn tiny_wheel_has_atomic_receipt_and_missing_hash_is_not_a_mismatch() {
    let mut fixture = Fixture::new();
    fixture.wheel(false);
    let verified = fixture.verified();
    let worker = fixture.worker();
    let plan = measured_plan(&worker, &verified, "wheel").await;
    let (job, completion) = worker
        .install_with_completion("wheel", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert_eq!(job.state, State::Installed, "{:?}", job.error);
    assert_eq!(
        command(
            job.directory.join("venv/bin/python").to_str().unwrap(),
            &["-I", "-B", "-c", "import vllm; print(vllm.VERSION)"],
            &job.directory
        ),
        "0.0.1"
    );
    let receipt = worker.receipt("wheel").unwrap();
    let evidence = completion.expect("fresh worker completion evidence");
    assert_eq!(
        evidence.receipt_sha256,
        hex::encode(Sha256::digest(
            std::fs::read(job.directory.join("receipt.complete.json")).unwrap()
        ))
    );
    assert_eq!(
        evidence.output_manifest_sha256,
        hex::encode(Sha256::digest(
            serde_json::to_vec(&receipt.manifest).unwrap()
        ))
    );
    let (_, repeated) = worker
        .install_with_completion("wheel", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert!(
        repeated.is_none(),
        "a retained journal is not fresh completion evidence"
    );
    assert!(receipt.toolchain.contains_key("pip"));
    assert!(receipt
        .installed_packages
        .iter()
        .any(|p| p.name == "pip" && p.origin.is_none()));
    assert_eq!(receipt.spec_digest, verified.spec_digest);
    assert_eq!(receipt.plan_digest, plan.digest);
    assert!(receipt
        .inputs
        .iter()
        .any(|i| i.hash_coverage.contains("no hash supplied") && i.observed_sha256.len() == 64));
    assert!(receipt
        .installed_packages
        .iter()
        .any(|p| p.name == "vllm" && p.version == "0.0.1"));
    assert!(receipt
        .manifest
        .iter()
        .any(|f| f.path.ends_with("vllm/__init__.py") && f.sha256.is_some()));
    assert_eq!(
        receipt.build_log_sha256,
        hex::encode(Sha256::digest(
            std::fs::read(job.directory.join("build.log")).unwrap()
        ))
    );
    if !plan.host.cgroup_available {
        assert!(receipt
            .warnings
            .iter()
            .any(|w| w.contains("no enforced memory ceiling")));
    }
    assert!(job.directory.join("receipt.complete.json").is_file());
    fixture.canary();
    let duplicate = worker
        .install("wheel", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert_eq!(duplicate.state, State::Installed);
    let mut changed = fixture.host.clone();
    changed.policy.cpus = 1;
    changed.python = None;
    let reconnect =
        Worker::new(changed, Arc::new(LocalInputs::default()), 0, 0).with_observation(OBSERVATION);
    assert_eq!(
        reconnect
            .install("wheel", &verified, &plan.digest, Cancellation::default())
            .await
            .unwrap()
            .state,
        State::Installed
    );
    for usage in [
        Usage {
            registered_profiles: vec!["profile".into()],
            ..Usage::default()
        },
        Usage {
            running_or_uncertain_processes: vec!["process".into()],
            ..Usage::default()
        },
        Usage {
            retained_deployment_bindings: vec!["binding".into()],
            ..Usage::default()
        },
    ] {
        assert!(worker.uninstall_preview("wheel", &usage).is_err());
    }
    let uninstall = worker
        .uninstall_preview("wheel", &Usage::default())
        .unwrap();
    assert!(worker
        .uninstall("wheel", "stale", &Usage::default())
        .is_err());
    worker
        .uninstall("wheel", &uninstall.digest, &Usage::default())
        .unwrap();
    assert!(!job.directory.exists());
    fixture.canary();
}
#[tokio::test] // T57
async fn patched_source_builds_and_stale_confirmation_has_no_effects() {
    let mut fixture = Fixture::new();
    fixture.source(false, false);
    let verified = fixture.verified();
    let worker = fixture.worker();
    assert!(worker
        .install("stale", &verified, "stale", Cancellation::default())
        .await
        .unwrap_err()
        .to_string()
        .contains("confirmation_stale"));
    assert!(!fixture.host.install_root.exists());
    let plan = measured_plan(&worker, &verified, "source").await;
    let job = worker
        .install("source", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert_eq!(job.state, State::Installed, "{:?}", job.error);
    assert_eq!(
        std::fs::read_to_string(job.directory.join("prefix/share/message.txt")).unwrap(),
        "after\n"
    );
    assert_eq!(
        command(
            job.directory.join("prefix/bin/tiny").to_str().unwrap(),
            &[],
            &job.directory
        ),
        "after"
    );
    let receipt = worker.receipt("source").unwrap();
    assert!(receipt.inputs.iter().any(|i| i.identity == "patch"));
    assert!(receipt.toolchain.contains_key("cmake"));
    fixture.canary();
}

#[tokio::test] // T57 / SPEC §13.2: the host reaps orphans, never the installer's children.
async fn installer_keeps_its_child_status_during_host_reconciliation() {
    const CHILD: &str = "KEYSTONE_TEST_INSTALL_SUBREAPER";
    // Subreaper supervision changes ownership process-wide. Isolate it from
    // the other tests and keep the installer and observer on one runtime thread.
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer_keeps_its_child_status_during_host_reconciliation",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    keystone_launchers::subreaper::start().unwrap();
    let mut fixture = Fixture::new();
    fixture.source(true, false);
    let verified = fixture.verified();
    let worker = fixture.worker();
    for (operation, steal_status) in [("sweep", false), ("missing-wait", true)] {
        let plan = measured_plan(&worker, &verified, operation).await;
        let directory = fixture.host.install_root.join(operation);
        let install = worker.install(operation, &verified, &plan.digest, Cancellation::default());
        tokio::pin!(install);
        let mut children = std::collections::HashSet::new();
        let mut released = false;
        let job = loop {
            tokio::select! {
                biased;
                result = &mut install => break result.unwrap(),
                () = tokio::time::sleep(Duration::from_millis(2)) => {}
            }
            if !directory.join("job.json").exists() {
                continue;
            }
            let status = worker.inspect(operation).unwrap();
            let reconciled = worker.reconcile(operation).unwrap();
            assert_eq!(reconciled.state, status.state);
            assert!(reconciled.charged);
            if let Some(identity) = status.process {
                children.insert(identity.pid);
                if !released && directory.join("source/helper-ready").exists() {
                    let pid = i32::try_from(identity.pid).unwrap();
                    assert!(pid > 1);
                    std::fs::write(directory.join("source/helper-release"), b"exit").unwrap();
                    // This current-thread runtime cannot poll the installer
                    // while we hold it here. Force a sweep (or a lost wait)
                    // in the gap between the configure step's exit and wait.
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    while !identity.exited() {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "configure did not exit"
                        );
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if steal_status {
                        // Simulate an independent waiter losing the status.
                        assert_eq!(
                            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
                            pid
                        );
                    }
                    released = true;
                }
            }
            keystone_launchers::subreaper::reap_orphans();
        };
        if steal_status {
            assert_eq!(job.state, State::OutcomeUnknown, "{:?}", job.error);
            assert!(job.charged);
            assert!(job.command.unwrap().exit_code.is_none());
            assert!(directory.join("source").is_dir());
        } else {
            assert_eq!(job.state, State::Installed, "{:?}", job.error);
            assert!(!job.charged);
            assert_eq!(job.command.unwrap().exit_code, Some(0));
            assert!(directory.join("prefix/bin/tiny").is_file());
        }
        assert!(released && children.len() > 1);
    }
}
#[tokio::test] // T57
async fn timeout_kills_owned_group_and_removes_partial_output() {
    let mut fixture = Fixture::new();
    fixture.source(true, false);
    fixture.value["build"]["limits"]["timeout"] = json!("1s");
    let verified = fixture.verified();
    let worker = fixture.worker();
    let plan = measured_plan(&worker, &verified, "timeout").await;
    let job = worker
        .install("timeout", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert_eq!(job.state, State::Failed, "{:?}", job.error);
    assert_eq!(job.error.as_deref(), Some("timeout"));
    assert!(!job.charged);
    assert!(!job.directory.join("source").exists());
    assert!(!job.directory.join("prefix").exists());
    assert!(worker.receipt("timeout").is_err());
    fixture.canary();
}
#[tokio::test] // T57
async fn cancellation_and_reconnect_do_not_duplicate_builds() {
    let mut fixture = Fixture::new();
    fixture.source(true, false);
    let verified = fixture.verified();
    let worker = fixture.worker();
    let plan = measured_plan(&worker, &verified, "cancel").await;
    let cancellation = Cancellation::default();
    let run_worker = worker.clone();
    let run_verified = verified.clone();
    let digest = plan.digest.clone();
    let cancel = cancellation.clone();
    let task = tokio::spawn(async move {
        run_worker
            .install("cancel", &run_verified, &digest, cancel)
            .await
            .unwrap()
    });
    for _ in 0..500 {
        if fixture
            .host
            .install_root
            .join("cancel/source/build-count")
            .exists()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(fixture
        .host
        .install_root
        .join("cancel/source/build-count")
        .exists());
    let duplicate = worker
        .install("cancel", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert_eq!(duplicate.state, State::Building);
    assert_eq!(
        std::fs::read_to_string(duplicate.directory.join("source/build-count")).unwrap(),
        "build\n"
    );
    assert!(worker
        .uninstall_preview("cancel", &Usage::default())
        .is_err());
    cancellation.cancel();
    let job = task.await.unwrap();
    assert_eq!(job.state, State::Cancelled, "{:?}", job.error);
    assert!(!job.charged);
    assert!(!job.directory.join("source").exists());
    fixture.canary();
}
#[test] // T57: isolate hostile inherited variables from other concurrently running tests.
fn inherited_environment_is_cleaned() {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "clean_environment_child", "--nocapture"])
        .env("KEYSTONE_FIXTURE_CHILD", "1")
        .env("PYTHONPATH", "/not/a/module")
        .env("PIP_INDEX_URL", "https://example.invalid/secret")
        .env("PIP_EXTRA_INDEX_URL", "https://example.invalid/secret")
        .env("AWS_SECRET_ACCESS_KEY", "fixture-secret")
        .env("LD_PRELOAD", "/nonexistent-fixture-library.so")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
#[tokio::test] // T57
async fn clean_environment_child() {
    if std::env::var_os("KEYSTONE_FIXTURE_CHILD").is_none() {
        return;
    }
    let mut fixture = Fixture::new();
    fixture.source(false, true);
    let verified = fixture.verified();
    let worker = fixture.worker();
    let plan = measured_plan(&worker, &verified, "clean").await;
    let job = worker
        .install("clean", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert_eq!(job.state, State::Installed, "{:?}", job.error);
    fixture.canary();
}

#[test] // T57: a killed client cannot cause a second build or speculative cleanup.
fn crash_then_reconcile_retains_uncertain_charges() {
    let mut fixture = Fixture::new();
    fixture.source(true, false);
    let verified = fixture.verified();
    let host = fixture.host.clone();
    let worker = fixture.worker();
    let bundle = fixture.home.path().join("source.bundle");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_worker_child", "--nocapture"])
        .env("KEYSTONE_CRASH_HOST", serde_json::to_string(&host).unwrap())
        .env(
            "KEYSTONE_CRASH_SPEC",
            fixture.home.path().join("engine.yaml"),
        )
        .env("KEYSTONE_CRASH_BUNDLE", &bundle)
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let source = host.install_root.join("crash/source");
    while !source.join("helper-ready").exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "crash fixture did not enter build"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "crash fixture exited early"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let before = worker.inspect("crash").unwrap();
    assert_eq!(before.state, State::Building);
    assert!(before.charged);
    // This unreaped Child handle owns the target, not a PID from the journal.
    assert!(child.id() > 1);
    child.kill().unwrap();
    child.wait().unwrap();
    // The direct child has a parent-death signal. Wait for its exit while
    // its live helper demonstrably still owns the build group.
    let leader = before.process.as_ref().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !leader.exited() {
        assert!(
            std::time::Instant::now() < deadline,
            "build leader did not exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let job = worker.reconcile("crash").unwrap();
    assert_eq!(job.state, State::OutcomeUnknown);
    assert!(job.charged);
    assert!(job.directory.join("source").exists());
    assert!(worker
        .uninstall_preview("crash", &Usage::default())
        .is_err());
    // Only this fixture releases the helper. A reaped or zombie leader
    // no longer keeps the charge once the final live group member exits.
    std::fs::write(source.join("helper-release"), b"exit").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let reconciled = loop {
        let job = worker.reconcile("crash").unwrap();
        if job.state == State::Failed {
            break job;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(!reconciled.charged);
    assert_eq!(reconciled.error.as_deref(), Some("worker_exit_reconciled"));
    assert!(reconciled.process.is_none());
    assert!(!reconciled.directory.join("source").exists());
    fixture.canary();
    assert_eq!(verified.document.source.unwrap().commit.len(), 40);
}
#[tokio::test] // T57
async fn crash_worker_child() {
    let Some(host) = std::env::var_os("KEYSTONE_CRASH_HOST") else {
        return;
    };
    let host: HostFacts = serde_json::from_str(host.to_str().unwrap()).unwrap();
    let verified =
        spec::load(Path::new(&std::env::var_os("KEYSTONE_CRASH_SPEC").unwrap())).unwrap();
    let source = verified.document.source.as_ref().unwrap();
    let mut inputs = LocalInputs::default();
    inputs.source_bundles.insert(
        (source.git.clone(), source.commit.clone()),
        std::env::var_os("KEYSTONE_CRASH_BUNDLE").unwrap().into(),
    );
    let worker = Worker::new(host, Arc::new(inputs), 0, 0).with_observation(OBSERVATION);
    let plan = measured_plan(&worker, &verified, "crash").await;
    let job = worker
        .install("crash", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    panic!(
        "crash worker completed before fault injection: {:?}, {:?}, {:?}",
        job.state, job.error, job.command
    );
}

#[tokio::test] // T57
async fn durable_cancellation_and_symlink_cleanup_preserve_outside_canary() {
    let mut fixture = Fixture::new();
    fixture.source(true, false);
    let verified = fixture.verified();
    let worker = fixture.worker();
    let plan = measured_plan(&worker, &verified, "durable").await;
    let running_worker = worker.clone();
    let digest = plan.digest.clone();
    let task = tokio::spawn(async move {
        running_worker
            .install("durable", &verified, &digest, Cancellation::default())
            .await
            .unwrap()
    });
    let directory = fixture.host.install_root.join("durable");
    for _ in 0..500 {
        if directory.join("source/build-count").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(directory.join("source/build-count").exists());
    std::os::unix::fs::symlink(
        fixture.home.path().join("canary"),
        directory.join("source/planted"),
    )
    .unwrap();
    let cancelled = worker.cancel("durable").await.unwrap();
    assert_eq!(cancelled.state, State::Cancelled);
    assert_eq!(task.await.unwrap().state, State::Cancelled);
    assert!(!directory.join("source").exists());
    fixture.canary();
}

#[tokio::test] // T57
async fn changed_host_policy_requires_a_new_confirmation() {
    let mut fixture = Fixture::new();
    fixture.wheel(true);
    let verified = fixture.verified();
    let original = fixture.worker();
    let plan = measured_plan(&original, &verified, "changed").await;
    let mut host = fixture.host.clone();
    host.policy.cpus = 1;
    let changed =
        Worker::new(host, Arc::new(LocalInputs::default()), 0, 0).with_observation(OBSERVATION);
    assert!(changed
        .install("changed", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap_err()
        .to_string()
        .contains("confirmation_stale"));
    assert!(!fixture.host.install_root.exists());
    fixture.canary();
}
#[tokio::test] // T57
async fn a_mismatched_artifact_keeps_observed_failure_evidence() {
    let mut fixture = Fixture::new();
    fixture.wheel(true);
    fixture.value["package"]["artifact"]["sha256"] = json!("0".repeat(64));
    let verified = fixture.verified();
    let worker = fixture.worker();
    let plan = measured_plan(&worker, &verified, "mismatch").await;
    let job = worker
        .install("mismatch", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert_eq!(job.state, State::Failed);
    assert!(job.error.unwrap().contains("SHA-256 mismatch"));
    let receipt: keystone_agent::engine_install::Receipt = serde_json::from_slice(
        &std::fs::read(job.directory.join("receipt.incomplete.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt.inputs[0].hash_coverage, "expected hash mismatch");
    assert_ne!(receipt.inputs[0].observed_sha256, "0".repeat(64));
    assert!(!job.directory.join("venv").exists());
    assert!(!job.directory.join("downloads").exists());
    fixture.canary();
}
#[tokio::test] // T57
async fn source_patch_offsets_are_refused_and_manual_bytes_are_untouched() {
    let mut fixture = Fixture::new();
    fixture.source(false, false);
    let patch = std::fs::read_to_string(fixture.home.path().join("change.diff"))
        .unwrap()
        .replace("@@ -1 +1 @@", "@@ -2 +2 @@");
    std::fs::write(fixture.home.path().join("change.diff"), &patch).unwrap();
    fixture.value["patches"][0]["sha256"] = json!(hex::encode(Sha256::digest(patch.as_bytes())));
    let verified = fixture.verified();
    let worker = fixture.worker();
    let plan = measured_plan(&worker, &verified, "offset").await;
    let job = worker
        .install("offset", &verified, &plan.digest, Cancellation::default())
        .await
        .unwrap();
    assert_eq!(job.state, State::Failed);
    assert_eq!(job.error.as_deref(), Some("patch_context_mismatch"));
    assert!(worker.receipt("offset").is_err());
    let manual = fixture.host.install_root.join("manual");
    std::fs::create_dir(&manual).unwrap();
    std::fs::write(manual.join("environment"), b"manual").unwrap();
    assert!(worker
        .uninstall_preview("manual", &Usage::default())
        .is_err());
    assert_eq!(
        std::fs::read(manual.join("environment")).unwrap(),
        b"manual"
    );
    fixture.canary();
}

// Inventory belongs to fixture setup, never to the production preview path.
// The S2 preview below is pure; install independently measures facts again.
async fn measured_plan(
    worker: &Worker,
    verified: &VerifiedSpec,
    operation: &str,
) -> spec::InstallPlan {
    let facts = worker.host_facts().await.unwrap();
    spec::preview_for_operation(verified, &facts, operation).unwrap()
}

#[tokio::test] // T57
async fn directories_without_job_records_do_not_block_admission_or_get_deleted() {
    let mut fixture = Fixture::new();
    fixture.wheel(true);
    let verified = fixture.verified();
    let worker = fixture.worker();
    let stray = fixture.host.install_root.join("orphan");
    std::fs::create_dir_all(&stray).unwrap();
    std::fs::write(stray.join("keep"), b"unowned").unwrap();
    let unknown = worker.reconcile("orphan").unwrap();
    assert_eq!(unknown.state, State::OutcomeUnknown);
    assert!(unknown.charged);
    assert_eq!(
        unknown.error.as_deref(),
        Some("installation_record_unknown")
    );
    assert!(worker
        .uninstall_preview("orphan", &Usage::default())
        .is_err());
    std::fs::set_permissions(
        &fixture.host.install_root,
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let plan = measured_plan(&worker, &verified, "independent").await;
    let installed = worker
        .install(
            "independent",
            &verified,
            &plan.digest,
            Cancellation::default(),
        )
        .await
        .unwrap();
    assert_eq!(installed.state, State::Installed, "{:?}", installed.error);
    assert_eq!(std::fs::read(stray.join("keep")).unwrap(), b"unowned");
    assert!(!stray.join("job.json").exists());
}

#[tokio::test] // T57
async fn local_wheel_metadata_must_match_the_declared_name_and_version() {
    for field in ["version", "name"] {
        let mut fixture = Fixture::new();
        fixture.wheel(true);
        if field == "version" {
            fixture.value["package"]["version"] = json!("0.0.2");
        } else {
            let wheel = fixture.home.path().join("vllm-0.0.1-py3-none-any.whl");
            command("python3", &["-I", "-S", "-c",
                "import zipfile,sys; p=sys.argv[1]; z=zipfile.ZipFile(p); files={n:z.read(n) for n in z.namelist()}; z.close(); files['vllm-0.0.1.dist-info/METADATA']=b'Name: sglang\\nVersion: 0.0.1\\n'; z=zipfile.ZipFile(p,'w'); [z.writestr(n,b) for n,b in files.items()]; z.close()",
                wheel.to_str().unwrap()], fixture.home.path());
            let bytes = std::fs::read(wheel).unwrap();
            fixture.value["package"]["artifact"]["bytes"] = json!(bytes.len());
            fixture.value["package"]["artifact"]["sha256"] =
                json!(hex::encode(Sha256::digest(&bytes)));
        }
        let verified = fixture.verified();
        let worker = fixture.worker();
        let plan = measured_plan(&worker, &verified, "identity").await;
        let job = worker
            .install("identity", &verified, &plan.digest, Cancellation::default())
            .await
            .unwrap();
        assert_eq!(job.state, State::Failed);
        assert_eq!(
            job.error.as_deref(),
            Some("artifact_wheel_identity_mismatch")
        );
    }
}
