//! T56 / ADR 0044: CPU-only declaration and preview evidence, not qualification.
use keystone_config::engine_install::{self as install, *};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/engine-install/engine.yaml")
}
fn package() -> Value {
    json!({"schema_version":1,"kind":"engine_install","engine":"vllm",
        "platform":{"os":"linux","arch":"aarch64"},"python":{"version":"3.12.12"},
        "package":{"name":"vllm","version":"0.30.0","index":"primary"},
        "package_indexes":[{"id":"primary","url":"https://example.invalid/simple"}],
        "build":{"backend":"python_wheel","env":{},"limits":{"memory":"12GiB","swap":"0GiB","cpus":2,"timeout":"60m","disk":"30GiB","processes":256}}})
}
fn host() -> HostFacts {
    HostFacts {
        platform: Platform {
            os: "linux".into(),
            arch: "aarch64".into(),
        },
        python: Some(PythonAvailable {
            version: "3.12.12".into(),
            executable: "/home/me/python/bin/python".into(),
        }),
        policy: Limits {
            memory: 16 << 30,
            swap: 1 << 30,
            cpus: 4,
            timeout: 7200,
            disk: 64 << 30,
            processes: 512,
        },
        cgroup_available: false,
        strict_sandbox_available: false,
        install_root: "/home/me/.local/share/keystone/engine-installs".into(),
        home: "/home/me".into(),
        tool_directories: Vec::new(),
        allowed_mirror_origins: Vec::new(),
    }
}
fn write_spec(root: &Path, value: &Value) -> PathBuf {
    let path = root.join("engine.yaml");
    std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
    path
}
fn verified(value: &Value) -> VerifiedSpec {
    let tmp = tempfile::tempdir().unwrap();
    install::load(&write_spec(tmp.path(), value)).unwrap()
}
fn digest(value: &Value) -> String {
    install::preview(&verified(value), &host()).unwrap().digest
}

#[test] // T56
fn closed_document_rejects_unknown_and_duplicate_fields() {
    for path in [
        "/hook",
        "/build/command",
        "/python/args",
        "/package/extra",
        "/platform/gpu",
        "/build/limits/ignore",
    ] {
        let mut value = package();
        let (parent, key) = path.rsplit_once('/').unwrap();
        value
            .pointer_mut(parent)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(key.into(), json!("never"));
        assert!(install::parse(&value.to_string()).is_err(), "{path}");
    }
    let text = package().to_string().replacen(
        "\"schema_version\":1",
        "\"schema_version\":1,\"schema_version\":1",
        1,
    );
    assert!(install::parse(&text)
        .unwrap_err()
        .to_string()
        .contains("duplicate"));
    for (pointer, value) in [
        ("/schema_version", json!(2)),
        ("/kind", json!("deployment")),
        ("/build/backend", json!("shell")),
        ("/build/env", json!({"PYTHONPATH":"/tmp/code"})),
        ("/build/env", json!({"MAX_JOBS":"2; command"})),
    ] {
        let mut spec = package();
        *spec
            .pointer_mut(pointer)
            .unwrap_or_else(|| panic!("missing {pointer}")) = value;
        assert!(install::parse(&spec.to_string()).is_err());
    }
}
#[test] // T56
fn exact_pins_and_https_indexes_only() {
    for version in [
        "latest",
        "main",
        "*",
        ">=0.30.0",
        "~=0.30",
        "0.30.*",
        "0.30.0; command",
        "0.30.0 @ https://example.invalid",
    ] {
        let mut spec = package();
        spec["package"]["version"] = json!(version);
        assert!(install::parse(&spec.to_string()).is_err(), "{version}");
    }
    for url in [
        "http://example.invalid/simple",
        "file:///tmp/index",
        "https://name:password@example.invalid/simple",
        "https://example.invalid/simple?token=secret",
    ] {
        let mut spec = package();
        spec["package_indexes"][0]["url"] = json!(url);
        assert!(install::parse(&spec.to_string()).is_err(), "{url}");
    }
    for version in ["0.30.0", "1.2.0rc1", "2.14.0+cu130"] {
        let mut spec = package();
        spec["package"]["version"] = json!(version);
        install::parse(&spec.to_string()).unwrap();
    }
    let base = install::load(&fixture()).unwrap();
    for commit in [
        "main",
        "v0.5.22",
        "92e894ef",
        "51926",
        "refs/pull/51926/head",
        "92e894ef904bfdb5c0cf2f2a541cbd4eec02357z",
    ] {
        let mut value = serde_json::to_value(&base.document).unwrap();
        value["source"]["commit"] = json!(commit);
        assert!(install::parse(&value.to_string()).is_err(), "{commit}");
    }
    let mut value = package();
    value["source"] = json!({"git":"https://example.invalid/source.git","commit":"a".repeat(40)});
    assert!(install::parse(&value.to_string()).is_err());
    value["source"] = Value::Null;
    value["package"]["index"] = json!("undeclared");
    assert!(install::parse(&value.to_string()).is_err());
}
#[test] // T56
fn document_paths_are_relative_normalised_and_bounded() {
    for path in [
        "../patch.diff",
        "/patch.diff",
        "a/../patch.diff",
        "./patch.diff",
        "a//patch.diff",
        "a/./patch.diff",
        "a\\patch.diff",
        "C:/patch.diff",
        "a/",
        "",
    ] {
        assert!(install::relative_path(path).is_err(), "{path}");
    }
    for path in ["patches/one.diff", "python/source.py"] {
        install::relative_path(path).unwrap();
    }
    let text = "a".repeat(1024 * 1024 + 1);
    assert!(install::parse(&text)
        .unwrap_err()
        .to_string()
        .contains("byte limit"));
    let deep = format!("nested: {}0{}", "[".repeat(65), "]".repeat(65));
    assert!(install::parse(&deep)
        .unwrap_err()
        .to_string()
        .contains("depth limit"));
    let alias = "schema_version: 1\nkind: engine_install\nengine: &engine vllm\nagain: *engine\n";
    assert!(install::parse(alias)
        .unwrap_err()
        .to_string()
        .contains("aliases"));
    let mut value = package();
    value["build"]["limits"]["memory"] = json!("0GiB");
    assert!(install::parse(&value.to_string()).is_err());
    value["build"]["limits"]["memory"] = json!("18446744073709551615TiB");
    assert!(install::parse(&value.to_string()).is_err());
}

#[test] // T56 / ADR 0044 / SPEC §15.3: reject invisible paths before execution.
fn relative_paths_reject_unicode_controls_and_formats_everywhere() {
    for character in [
        '\n',
        '\r',
        '\t',
        '\u{85}',
        '\u{202e}',
        '\u{2066}',
        '\u{200b}',
        '\u{200d}',
        '\u{feff}',
        '\u{e0001}',
    ] {
        let path = format!("nested/bad{character}name");
        assert!(install::relative_path(&path).is_err(), "{character:?}");
        for field in ["patches", "lock"] {
            let mut spec = package();
            let declaration = json!({"path":path,"sha256":"a".repeat(64)});
            spec[field] = if field == "patches" {
                json!([declaration])
            } else {
                declaration
            };
            assert!(
                install::parse(&spec.to_string()).is_err(),
                "{field}: {character:?}"
            );
        }
        let mut spec = source_spec();
        spec["source"]["subdirectory"] = json!(path);
        assert!(
            install::parse(&spec.to_string()).is_err(),
            "subdirectory: {character:?}"
        );
        let mut spec = source_spec();
        spec["source"]["submodules"][0]["path"] = json!(path);
        assert!(
            install::parse(&spec.to_string()).is_err(),
            "submodule: {character:?}"
        );
        let patch = format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-old\n+new\n"
        );
        assert!(
            install::patch_targets(patch.as_bytes(), 1).is_err(),
            "target: {character:?}"
        );
        let root = tempfile::tempdir().unwrap();
        let mut lock = lock_for_package();
        lock["artifacts"][0]["path"] = json!(path);
        assert!(
            install::load(&strict_spec(root.path(), &lock)).is_err(),
            "lock: {character:?}"
        );
    }
    install::relative_path("visible/日本語 source.py").unwrap();
}

#[test] // T56 / ADR 0044 / SPEC §15.3: raw plan URLs follow the path display policy.
fn https_urls_reject_unicode_controls_and_formats_everywhere() {
    let mut package_spec = package();
    package_spec["package"]["artifact"] = json!({
        "url":"https://example.invalid/vllm.whl","bytes":1
    });
    let mut source = source_spec();
    source["build"]["packages"][0]["artifact"] = json!({
        "url":"https://example.invalid/build.whl","bytes":1
    });
    let mut archive = package();
    archive.as_object_mut().unwrap().remove("package");
    archive.as_object_mut().unwrap().remove("python");
    archive["package_indexes"] = json!([]);
    archive["build"]["backend"] = json!("native_archive");
    archive["archive"] = json!({"url":"https://example.invalid/engine.tar.gz","bytes":1});
    let cases = [
        (&package_spec, "/package_indexes/0/url"),
        (&package_spec, "/package/artifact/url"),
        (&source, "/source/git"),
        (&source, "/source/submodules/0/git"),
        (&source, "/build/packages/0/artifact/url"),
        (&archive, "/archive/url"),
    ];
    for (spec, _) in cases {
        install::parse(&spec.to_string()).unwrap();
    }
    for character in [
        '\n',
        '\r',
        '\t',
        '\u{85}',
        '\u{202e}',
        '\u{2066}',
        '\u{200b}',
        '\u{200d}',
        '\u{feff}',
        '\u{e0001}',
    ] {
        // Put the character before the filename so artifact path checks alone
        // cannot hide a missing URL check.
        let url = format!("https://example.invalid/bad{character}directory/file.whl");
        for (base, pointer) in cases {
            let mut spec = base.clone();
            *spec.pointer_mut(pointer).unwrap() = json!(url);
            let error = install::parse(&spec.to_string()).unwrap_err();
            assert!(
                error.to_string().contains("control or format characters"),
                "{pointer}: {character:?}: {error}"
            );
        }
        for field in ["url", "origin"] {
            let root = tempfile::tempdir().unwrap();
            let mut lock = lock_for_package();
            lock["artifacts"][0][field] = json!(url);
            let error = install::load(&strict_spec(root.path(), &lock)).unwrap_err();
            assert!(
                error.to_string().contains("control or format characters"),
                "lock {field}: {character:?}: {error}"
            );
        }
        assert!(install::remote_origin_allowed(&url, &host()).is_err());
    }
    let mut visible = package();
    visible["package_indexes"][0]["url"] = json!("https://example.invalid/日本語");
    let plan = install::preview(&verified(&visible), &host()).unwrap();
    assert_eq!(
        plan.spec.package_indexes[0].url,
        visible["package_indexes"][0]["url"].as_str().unwrap()
    );
}

#[test] // T56 / ADR 0044 §2 / SPEC §15.3: honest warnings, no Git preview probe.
fn preview_discloses_git_requirement_and_standard_mode_trust_limits() {
    let plan = install::preview(&verified(&source_spec()), &host()).unwrap();
    for warning in [
        "Git 2.37 or newer required for source fetches and checked when installation starts.",
        "Standard mode upstream code can fetch from elsewhere and read the host user's files and Keystone role credentials.",
        "Package indexes receive only prechecks; subsequent pip DNS, redirect and index-link traffic is not address-pinned.",
    ] {
        assert!(plan.warnings.iter().any(|actual| actual == warning), "{warning}");
    }
    let package_plan = install::preview(&verified(&package()), &host()).unwrap();
    assert!(package_plan
        .warnings
        .iter()
        .any(|warning| warning.contains("not address-pinned")));
    assert!(!package_plan
        .warnings
        .iter()
        .any(|warning| warning.starts_with("Git 2.37")));
}

const GOOD: &str =
    "diff --git a/first.py b/first.py\n--- a/first.py\n+++ b/first.py\n@@ -1 +1 @@\n-old\n+new\n";
fn patched_root(patches: &[(&str, &[u8])]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let mut value = serde_json::to_value(install::load(&fixture()).unwrap().document).unwrap();
    value["patches"] = json!([]);
    for (path, bytes) in patches {
        let file = tmp.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
        value["patches"]
            .as_array_mut()
            .unwrap()
            .push(json!({"path":path,"sha256":sha(bytes),"strip":1}));
    }
    let path = write_spec(tmp.path(), &value);
    (tmp, path)
}
#[test] // T56
fn every_patch_target_is_checked_including_later_targets() {
    assert_eq!(
        install::patch_targets(GOOD.as_bytes(), 1).unwrap(),
        ["first.py"]
    );
    for bad in [
        "a/../../escape",
        "/outside",
        "a/.git/config",
        "a/dir/../escape",
        "a/C:/escape",
        "a\\escape",
        "a",
    ] {
        let extra =
            format!("diff --git {bad} {bad}\n--- {bad}\n+++ {bad}\n@@ -1 +1 @@\n-old\n+new\n");
        let bytes = format!("{GOOD}{extra}");
        assert!(
            install::patch_targets(bytes.as_bytes(), 1).is_err(),
            "{bad}"
        );
        let (_root, spec) = patched_root(&[("patches/bad.diff", bytes.as_bytes())]);
        assert!(install::load(&spec).is_err(), "{bad}");
    }
    for bad in [
        "GIT binary patch\nliteral 4\n",
        "Binary files a/x and b/x differ\n",
        "new file mode 120000\n",
        "rename from ../../escape\n",
        "@@ -1 +1 @@\n-old\n",
        "--- a/x\n+++ b/x\n",
    ] {
        assert!(install::patch_targets(bad.as_bytes(), 1).is_err(), "{bad}");
    }
    assert!(install::patch_targets(b"\0binary", 0).is_err());
    let create = "--- /dev/null\n+++ b/new.py\n@@ -0,0 +1 @@\n+new\n";
    assert_eq!(
        install::patch_targets(create.as_bytes(), 1).unwrap(),
        ["new.py"]
    );
}
#[test] // T56
fn patch_hashes_and_order_bind_the_preview() {
    let second = GOOD.replace("first.py", "second.py");
    let (_root, spec) = patched_root(&[
        ("patches/first.diff", GOOD.as_bytes()),
        ("patches/second.diff", second.as_bytes()),
    ]);
    let parsed = install::load(&spec).unwrap();
    let plan = install::preview(&parsed, &host()).unwrap();
    assert_eq!(
        plan.patches
            .iter()
            .map(|p| p.path.as_str())
            .collect::<Vec<_>>(),
        ["patches/first.diff", "patches/second.diff"]
    );
    let patch_commands: Vec<_> = plan
        .invocations
        .iter()
        .filter(|i| i.argv.iter().any(|a| a == "apply"))
        .collect();
    assert!(patch_commands[0]
        .argv
        .last()
        .unwrap()
        .ends_with("first.diff"));
    assert!(patch_commands[1]
        .argv
        .last()
        .unwrap()
        .ends_with("second.diff"));
    let mut reversed = parsed.clone();
    reversed.document.patches.reverse();
    reversed.patches.reverse();
    assert_ne!(
        plan.digest,
        install::preview(&reversed, &host()).unwrap().digest
    );
    std::fs::write(spec.parent().unwrap().join("patches/first.diff"), second).unwrap();
    assert!(install::load(&spec)
        .unwrap_err()
        .to_string()
        .contains("SHA-256 mismatch"));
}
#[cfg(unix)]
#[test] // T56
fn no_symlink_or_special_file_can_supply_a_patch_or_spec() {
    use std::os::unix::fs::symlink;
    let (root, spec) = patched_root(&[("patches/first.diff", GOOD.as_bytes())]);
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("first.diff"), GOOD).unwrap();
    std::fs::remove_file(root.path().join("patches/first.diff")).unwrap();
    symlink(
        outside.path().join("first.diff"),
        root.path().join("patches/first.diff"),
    )
    .unwrap();
    assert!(install::load(&spec).is_err());
    std::fs::remove_file(root.path().join("patches/first.diff")).unwrap();
    std::fs::remove_dir(root.path().join("patches")).unwrap();
    symlink(outside.path(), root.path().join("patches")).unwrap();
    assert!(install::load(&spec).is_err());
    let link = root.path().join("linked.yaml");
    symlink(&spec, &link).unwrap();
    assert!(install::load(&link).is_err());
    std::fs::remove_file(root.path().join("patches")).unwrap();
    std::fs::create_dir(root.path().join("patches")).unwrap();
    let fifo =
        std::ffi::CString::new(root.path().join("patches/first.diff").to_str().unwrap()).unwrap();
    // SAFETY: valid NUL-terminated pathname in a private test directory.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(install::load(&spec)
        .unwrap_err()
        .to_string()
        .contains("regular file"));
}
#[test] // T56
fn published_patch_fixture_is_one_exact_multi_target_file() {
    let parsed = install::load(&fixture()).unwrap();
    assert_eq!(
        parsed.document.source.as_ref().unwrap().commit,
        "92e894ef904bfdb5c0cf2f2a541cbd4eec023573"
    );
    assert_eq!(parsed.patches.len(), 1);
    let patch = &parsed.patches[0];
    assert_eq!(
        sha(&patch.bytes),
        "46ec5d560bd8507c2a5f935092af98c1d803bb10d2c2cf872b6c68a1c0bf02d8"
    );
    assert_eq!(
        patch.targets,
        [
            "python/sglang/srt/layers/quantization/inkling2.py",
            "python/sglang/srt/models/inkling2.py",
            "python/sglang/srt/models/inkling_common/inkling2_attn.py"
        ]
    );
    let plan = install::preview(&parsed, &host()).unwrap();
    assert_eq!(plan.mode, Mode::Standard);
    assert_eq!(plan.downloads.len(), 9);
    assert!(plan
        .downloads
        .iter()
        .all(|d| d.hash_status == "no hash available"));
    assert!(plan
        .invocations
        .iter()
        .all(|i| !["sh", "bash", "sudo"].contains(&i.argv[0].as_str())));
    assert!(plan
        .invocations
        .iter()
        .any(|i| i.argv.iter().any(|a| a == "--wheel")));
    assert!(plan
        .invocations
        .iter()
        .all(|i| i.cwd.starts_with(&plan.destination)));
    assert!(plan
        .downloads
        .iter()
        .all(|d| d.destination.starts_with(&plan.destination)));
}
#[test] // T56: the guide's example files load and preview; not qualification.
fn documented_examples_load_and_preview() {
    let mut facts = host();
    facts.platform.arch = "x86_64".into();
    facts.python.as_mut().unwrap().version = "3.12.13".into();
    for name in ["vllm-0.35.0.yaml", "llamacpp-source.yaml"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/examples/engine-install")
            .join(name);
        let plan = install::preview(&install::load(&path).unwrap(), &facts).unwrap();
        assert_eq!(plan.mode, Mode::Standard, "{name}");
    }
}
#[test] // T56
fn unavailable_platform_python_roots_and_strict_confinement_refuse() {
    let parsed = verified(&package());
    let facts = host();
    let mut bad = facts.clone();
    bad.platform.arch = "x86_64".into();
    assert!(install::preview(&parsed, &bad)
        .unwrap_err()
        .to_string()
        .contains("wrong platform"));
    let mut bad = facts.clone();
    bad.python.as_mut().unwrap().version = "3.12.11".into();
    assert!(install::preview(&parsed, &bad).is_err());
    let mut bad = facts.clone();
    bad.python = None;
    assert!(install::preview(&parsed, &bad).is_err());
    for path in [
        "/usr/local",
        "/home/other/install",
        "/home/me/../other/install",
        "/home/me",
        "relative",
        "/home/me//install",
    ] {
        let mut bad = facts.clone();
        bad.install_root = path.into();
        assert!(install::preview(&parsed, &bad).is_err(), "{path}");
    }
    let mut value = package();
    value["install"] = json!({"mode":"strict"});
    assert!(install::parse(&value.to_string())
        .unwrap_err()
        .to_string()
        .contains("complete hashed lock"));
}

fn lock_for_package() -> Value {
    json!({"schema_version":1,"platform":{"os":"linux","arch":"aarch64"},"python":{"version":"3.12.12"},"roots":["engine","python"],
        "artifacts":[
            {"id":"engine","role":"runtime_dependency","name":"vllm","version":"0.30.0","url":"https://example.invalid/vllm-0.30.0-py3-none-any.whl","index":"primary","bytes":100,"sha256":"a".repeat(64),"dependencies":["dependency"]},
            {"id":"dependency","role":"runtime_dependency","name":"dependency","version":"1.2.3","url":"https://example.invalid/dependency-1.2.3-py3-none-any.whl","index":"primary","bytes":200,"sha256":"b".repeat(64)},
            {"id":"python","role":"python","name":"python","version":"3.12.12","url":"https://example.invalid/python.tar.gz","bytes":300,"sha256":"c".repeat(64)}]})
}
fn strict_spec(root: &Path, lock: &Value) -> PathBuf {
    let bytes = serde_json::to_vec(lock).unwrap();
    std::fs::write(root.join("engine.lock.json"), &bytes).unwrap();
    let mut spec = package();
    spec["install"] = json!({"mode":"strict"});
    spec["lock"] = json!({"path":"engine.lock.json","sha256":sha(&bytes)});
    write_spec(root, &spec)
}
#[test] // T56
fn strict_mode_requires_complete_hashed_matching_lock_and_offline_limits() {
    let tmp = tempfile::tempdir().unwrap();
    let path = strict_spec(tmp.path(), &lock_for_package());
    let parsed = install::load(&path).unwrap();
    assert!(install::preview(&parsed, &host()).is_err());
    let mut facts = host();
    facts.cgroup_available = true;
    facts.strict_sandbox_available = true;
    let plan = install::preview(&parsed, &facts).unwrap();
    assert_eq!(plan.mode, Mode::Strict);
    assert!(!plan.network_during_build);
    assert_eq!(plan.memory_enforcement, "cgroup_v2");
    assert!(plan.downloads.iter().all(|d| d.expected_sha256.is_some()));
    for call in plan
        .invocations
        .iter()
        .filter(|i| i.argv.iter().any(|a| a == "pip"))
    {
        assert!(call.argv.iter().any(|a| a == "--no-index"));
        assert!(call.argv.iter().any(|a| a == "--no-deps"));
        assert!(!call.argv.iter().any(|a| a.contains("https://")));
    }
    for mutation in 0..10 {
        let mut lock = lock_for_package();
        match mutation {
            0 => {
                lock["artifacts"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("sha256");
            }
            1 => lock["artifacts"][0]["sha256"] = json!("bad"),
            2 => lock["artifacts"][0]["dependencies"] = json!(["missing"]),
            3 => lock["artifacts"][0]["version"] = json!("0.31.0"),
            4 => lock["platform"]["arch"] = json!("x86_64"),
            5 => lock["python"]["version"] = json!("3.12.11"),
            6 => lock["artifacts"][0]["index"] = json!("unknown"),
            7 => lock["artifacts"][0]["bytes"] = json!(0),
            8 => lock["roots"] = json!(["engine"]),
            _ => lock["artifacts"][0]["command"] = json!(["sh"]),
        }
        assert!(
            install::load(&strict_spec(tmp.path(), &lock)).is_err(),
            "mutation {mutation}"
        );
    }
    let path = strict_spec(tmp.path(), &lock_for_package());
    std::fs::write(tmp.path().join("engine.lock.json"), b"{}").unwrap();
    assert!(install::load(&path)
        .unwrap_err()
        .to_string()
        .contains("lock SHA-256 mismatch"));
}
#[test] // T56
fn missing_independent_hash_is_not_a_mismatch() {
    let observed = install::verify_artifact(b"payload", None).unwrap();
    assert!(observed.expected.is_none());
    assert_eq!(observed.observed, sha(b"payload"));
    let pin = sha(b"payload");
    assert!(install::verify_artifact(b"payload", Some(&pin)).is_ok());
    assert!(install::verify_artifact(b"substitution", Some(&pin)).is_err());
    let mut value = package();
    value["package"]["artifact"] =
        json!({"url":"https://example.invalid/vllm.whl","bytes":7,"sha256":pin});
    let plan = install::preview(&verified(&value), &host()).unwrap();
    assert_eq!(
        plan.downloads[0].expected_sha256.as_ref(),
        Some(&sha(b"payload"))
    );
    assert_eq!(plan.downloads[0].hash_status, "expected SHA-256");
}
#[test] // T56
fn host_policy_clamps_limits_and_every_supported_parallelism_knob() {
    let mut value = package();
    value["build"]["env"] = json!({"MAX_JOBS":"64","NVCC_THREADS":"64","CARGO_BUILD_JOBS":"64","NINJA_NUM_JOBS":"64","CMAKE_BUILD_PARALLEL_LEVEL":"64","OMP_NUM_THREADS":"64"});
    let mut facts = host();
    facts.policy.memory = 8 << 30;
    facts.policy.cpus = 1;
    facts.policy.disk = 20 << 30;
    facts.policy.timeout = 1800;
    facts.policy.processes = 64;
    let plan = install::preview(&verified(&value), &facts).unwrap();
    assert_eq!(plan.limits.memory, 8 << 30);
    assert_eq!(plan.limits.cpus, 1);
    assert_eq!(plan.limits.disk, 20 << 30);
    assert_eq!(plan.limits.timeout, 1800);
    assert_eq!(plan.limits.processes, 64);
    for call in &plan.invocations {
        for name in [
            "MAX_JOBS",
            "NVCC_THREADS",
            "CARGO_BUILD_JOBS",
            "NINJA_NUM_JOBS",
            "CMAKE_BUILD_PARALLEL_LEVEL",
            "OMP_NUM_THREADS",
        ] {
            assert_eq!(call.env.get(name).unwrap(), "1");
        }
    }
    assert_eq!(plan.memory_enforcement, "bounded_parallelism_only");
    assert!(plan
        .warnings
        .iter()
        .any(|w| w.contains("no enforced memory ceiling")));
}
#[test] // T56
fn digest_binds_each_material_document_and_host_field() {
    let base = package();
    let original = digest(&base);
    for (pointer, value) in [
        ("/engine", json!("sglang")),
        ("/package/name", json!("other")),
        ("/package/version", json!("0.31.0")),
        (
            "/package_indexes/0/url",
            json!("https://example.invalid/other"),
        ),
        ("/build/limits/memory", json!("11GiB")),
        ("/build/limits/swap", json!("1GiB")),
        ("/build/limits/cpus", json!(1)),
        ("/build/limits/timeout", json!("30m")),
        ("/build/limits/disk", json!("20GiB")),
        ("/build/limits/processes", json!(128)),
    ] {
        let mut value_spec = base.clone();
        *value_spec.pointer_mut(pointer).unwrap() = value;
        assert_ne!(original, digest(&value_spec), "{pointer}");
    }
    for extra in [
        json!({"MAX_JOBS":"1"}),
        json!({"TORCH_CUDA_ARCH_LIST":"12.1"}),
    ] {
        let mut spec = base.clone();
        spec["build"]["env"] = extra;
        assert_ne!(original, digest(&spec));
    }
    let parsed = verified(&base);
    for mutation in 0..13 {
        let mut facts = host();
        match mutation {
            0 => facts.python.as_mut().unwrap().executable = "/home/me/other/python".into(),
            1 => facts.policy.memory -= 1,
            2 => facts.policy.swap = 0,
            3 => facts.policy.cpus -= 1,
            4 => facts.policy.timeout -= 1,
            5 => facts.policy.disk -= 1,
            6 => facts.policy.processes -= 1,
            7 => facts.cgroup_available = true,
            8 => facts.strict_sandbox_available = true,
            9 => facts.install_root = "/home/me/other".into(),
            10 => facts.home = "/home".into(),
            11 => facts.tool_directories = vec!["/usr/local/bin".into(), "/usr/bin".into()],
            _ => facts.allowed_mirror_origins = vec!["https://mirror.invalid".into()],
        }
        assert_ne!(
            original,
            install::preview(&parsed, &facts).unwrap().digest,
            "host mutation {mutation}"
        );
    }
    let fixture_spec = install::load(&fixture()).unwrap();
    let fixture_digest = install::preview(&fixture_spec, &host()).unwrap().digest;
    for mutation in 0..5 {
        let mut spec = fixture_spec.clone();
        match mutation {
            0 => spec.document.source.as_mut().unwrap().commit = "a".repeat(40),
            1 => {
                spec.document.source.as_mut().unwrap().git =
                    "https://example.invalid/source.git".into()
            }
            2 => spec.document.source.as_mut().unwrap().subdirectory = Some("other".into()),
            3 => spec.document.source.as_mut().unwrap().tree_sha256 = Some("a".repeat(64)),
            _ => spec.document.prerequisites.cuda_toolkit = Some("13.1".into()),
        }
        assert_ne!(
            fixture_digest,
            install::preview(&spec, &host()).unwrap().digest
        );
    }
}
#[test] // T56
fn digest_is_stable_under_yaml_key_reordering() {
    let base = package();
    let compact = base.to_string();
    let value = install::parse(&compact).unwrap();
    let mut reordered = String::new();
    for (key, value) in base.as_object().unwrap().iter().rev() {
        reordered.push_str(&format!("{key}: {value}\n"));
    }
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("engine.yaml");
    std::fs::write(&file, reordered).unwrap();
    let parsed = install::load(&file).unwrap();
    assert_eq!(
        serde_json::to_value(value).unwrap(),
        serde_json::to_value(&parsed.document).unwrap()
    );
    assert_eq!(
        digest(&base),
        install::preview(&parsed, &host()).unwrap().digest
    );
}
#[test] // T56
fn non_python_backends_have_closed_distinct_plans() {
    let mut cmake = package();
    cmake.as_object_mut().unwrap().remove("package");
    cmake.as_object_mut().unwrap().remove("python");
    cmake.as_object_mut().unwrap().remove("package_indexes");
    cmake["source"] = json!({"git":"https://example.invalid/source.git","commit":"a".repeat(40)});
    cmake["engine"] = json!("llamacpp");
    cmake["build"]["backend"] = json!("cmake");
    cmake["build"]["cmake"] =
        json!({"build_type":"Release","cuda":true,"cuda_architectures":[121]});
    cmake["build"]["tools"] = json!([{"name":"cmake","version":"4.4.5"}]);
    let plan = install::preview(&verified(&cmake), &host()).unwrap();
    assert!(plan.invocations.iter().any(|i| i.argv[0] == "cmake"));
    // ADR 0029 §2: the installed binary finds its libraries in `<prefix>/lib`.
    let configure = &plan
        .invocations
        .iter()
        .find(|i| i.argv[1] == "-S")
        .unwrap()
        .argv;
    for wanted in [
        "-DCMAKE_INSTALL_LIBDIR=lib",
        "-DCMAKE_INSTALL_RPATH=$ORIGIN/../lib",
    ] {
        assert!(configure.iter().any(|a| a == wanted), "{configure:?}");
    }
    let mut invalid = cmake.clone();
    invalid["build"]["cmake"]["args"] = json!(["-Danything=1"]);
    assert!(install::parse(&invalid.to_string()).is_err());
    invalid = cmake.clone();
    invalid["python"] = json!({"version":"3.12.12"});
    assert!(install::parse(&invalid.to_string()).is_err());
    let mut native = cmake;
    native.as_object_mut().unwrap().remove("source");
    native["archive"] = json!({"url":"https://example.invalid/engine.tar.gz","bytes":4096});
    native["build"]["backend"] = json!("native_archive");
    native["build"].as_object_mut().unwrap().remove("cmake");
    native["build"].as_object_mut().unwrap().remove("tools");
    let plan = install::preview(&verified(&native), &host()).unwrap();
    assert!(plan.invocations.is_empty());
    assert_eq!(plan.downloads[0].bytes, Some(4096));
}

#[cfg(target_os = "linux")]
#[test] // T56: syscall tripwire proves preview cannot open, connect or spawn.
fn preview_has_no_network_process_or_filesystem_calls() {
    const CHILD: &str = "KEYSTONE_T56_PREVIEW_TRIPWIRE";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "preview_has_no_network_process_or_filesystem_calls",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let parsed = install::load(&fixture()).unwrap();
    let facts = host();
    let syscall = [
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_clone,
        libc::SYS_clone3,
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_connect,
        libc::SYS_openat,
        libc::SYS_unlinkat,
        libc::SYS_mkdirat,
        libc::SYS_renameat,
    ];
    #[cfg(target_arch = "x86_64")]
    let syscall = syscall.into_iter().chain([
        libc::SYS_fork,
        libc::SYS_vfork,
        libc::SYS_open,
        libc::SYS_creat,
        libc::SYS_unlink,
        libc::SYS_mkdir,
        libc::SYS_rename,
    ]);
    let mut filter = vec![libc::sock_filter {
        code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
        jt: 0,
        jf: 0,
        k: 0,
    }];
    for call in syscall {
        filter.push(libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: 1,
            k: call as u32,
        });
        filter.push(libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_KILL_PROCESS,
        });
    }
    filter.push(libc::sock_filter {
        code: (libc::BPF_RET | libc::BPF_K) as u16,
        jt: 0,
        jf: 0,
        k: libc::SECCOMP_RET_ALLOW,
    });
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: installs a well-formed read-only filter in this dedicated child;
    // all buffers remain live through prctl. There is no production hook.
    unsafe {
        assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        assert_eq!(
            libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program),
            0
        );
    }
    let plan = install::preview(&parsed, &facts).unwrap();
    assert_eq!(plan.patches.len(), 1);
    // The preview has passed the tripwire. Exit without test-thread allocator
    // teardown, which may independently read a kernel overcommit setting.
    unsafe {
        libc::_exit(0);
    }
}

#[test] // T56, T57
fn strict_source_lock_covers_tools_submodules_and_staged_interpreter() {
    let tmp = tempfile::tempdir().unwrap();
    let fixture_spec = install::load(&fixture()).unwrap();
    let mut spec = serde_json::to_value(&fixture_spec.document).unwrap();
    spec["patches"] = json!([]);
    spec["source"]["submodules"] = json!([{
        "path":"third_party/kernels",
        "git":"https://example.invalid/kernels.git",
        "commit":"e".repeat(40)
    }]);
    spec["install"] = json!({"mode":"strict"});
    let mut lock = lock_for_package();
    lock["roots"] = json!(["source", "python"]);
    lock["artifacts"]
        .as_array_mut()
        .unwrap()
        .retain(|a| a["id"] == "python");
    let mut dependencies = vec!["rust".to_string(), "submodule".to_string()];
    for package in &fixture_spec.document.build.packages {
        dependencies.push(package.name.clone());
        lock["artifacts"].as_array_mut().unwrap().push(json!({
            "id":package.name,"role":"build_dependency","name":package.name,
            "version":package.version,"index":package.index,
            "url":format!("https://example.invalid/{}.whl",package.name),
            "bytes":100,"sha256":"d".repeat(64)
        }));
    }
    lock["artifacts"].as_array_mut().unwrap().extend([
        json!({"id":"source","role":"source","name":"sglang","version":"92e894ef904bfdb5c0cf2f2a541cbd4eec023573","origin":"https://github.com/sgl-project/sglang.git","url":"https://example.invalid/sglang.bundle","bytes":100,"sha256":"a".repeat(64),"dependencies":dependencies}),
        json!({"id":"rust","role":"build_tool","name":"rust","version":"1.92.0","url":"https://example.invalid/rust.tar.gz","bytes":100,"sha256":"b".repeat(64)}),
        json!({"id":"submodule","role":"submodule","name":"kernels","version":"e".repeat(40),"origin":"https://example.invalid/kernels.git","url":"https://example.invalid/kernels.bundle","path":"third_party/kernels","bytes":100,"sha256":"c".repeat(64)})
    ]);
    let write = |spec: &mut Value, lock: &Value| {
        let bytes = serde_json::to_vec(lock).unwrap();
        std::fs::write(tmp.path().join("engine.lock.json"), &bytes).unwrap();
        spec["lock"] = json!({"path":"engine.lock.json","sha256":sha(&bytes)});
        write_spec(tmp.path(), spec)
    };
    let parsed = install::load(&write(&mut spec, &lock)).unwrap();
    let mut facts = host();
    facts.python = None;
    facts.cgroup_available = true;
    facts.strict_sandbox_available = true;
    let plan = install::preview(&parsed, &facts).unwrap();
    assert!(plan
        .invocations
        .iter()
        .any(|i| i.argv[0].ends_with("interpreter/bin/python")));
    assert!(plan
        .invocations
        .iter()
        .any(|i| i.cwd.ends_with("source/third_party/kernels")));
    assert!(!plan
        .invocations
        .iter()
        .any(|i| i.argv.iter().any(|a| a.starts_with("https://"))));
    // T56 / ADR 0044 §2: even a locked tool archive containing Git cannot
    // replace the trusted Git that must pass the pre-download version gate.
    assert_eq!(plan.invocations[0].argv[0], "git");
    assert!(plan
        .invocations
        .iter()
        .filter(|i| i.argv[0] == "git")
        .all(|i| i.env["PATH"] == "/usr/bin:/bin"));
    assert!(plan
        .invocations
        .iter()
        .filter(|i| i.argv[0] != "git")
        .any(|i| i.env["PATH"].contains("/tools/rust/bin")));
    let original = plan.digest;
    let mut changed = lock.clone();
    changed["artifacts"][0]["sha256"] = json!("f".repeat(64));
    let changed = install::load(&write(&mut spec, &changed)).unwrap();
    assert_ne!(original, install::preview(&changed, &facts).unwrap().digest);
    for (key, value) in [
        ("version", json!("main")),
        ("path", json!("../escape")),
        ("sha256", json!("bad")),
    ] {
        let mut bad = lock.clone();
        let entry = bad["artifacts"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|a| a["id"] == "submodule")
            .unwrap();
        entry[key] = value;
        assert!(install::load(&write(&mut spec, &bad)).is_err());
    }
    let mut bad = lock.clone();
    bad["artifacts"]
        .as_array_mut()
        .unwrap()
        .retain(|a| a["id"] != "rust");
    for entry in bad["artifacts"].as_array_mut().unwrap() {
        if let Some(deps) = entry.get_mut("dependencies").and_then(Value::as_array_mut) {
            deps.retain(|d| d != "rust");
        }
    }
    assert!(install::load(&write(&mut spec, &bad))
        .unwrap_err()
        .to_string()
        .contains("build tool"));
    for mutation in 0..3 {
        let mut bad_spec = spec.clone();
        match mutation {
            0 => bad_spec["source"]["submodules"] = json!([]),
            1 => bad_spec["source"]["submodules"][0]["commit"] = json!("f".repeat(40)),
            _ => {
                bad_spec["source"]["submodules"][0]["git"] =
                    json!("https://example.invalid/other.git")
            }
        }
        assert!(install::load(&write(&mut bad_spec, &lock)).is_err());
    }
    let mut duplicate = lock.clone();
    let mut entry = duplicate["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "submodule")
        .unwrap()
        .clone();
    entry["id"] = json!("duplicate-submodule");
    duplicate["artifacts"].as_array_mut().unwrap().push(entry);
    duplicate["roots"]
        .as_array_mut()
        .unwrap()
        .push(json!("duplicate-submodule"));
    assert!(install::load(&write(&mut spec, &duplicate)).is_err());
}

#[test] // T56
fn json_schemas_cover_the_closed_document_fields() {
    let schema: Value =
        serde_json::from_str(include_str!("../../../schemas/engine-install.schema.json")).unwrap();
    let lock_schema: Value = serde_json::from_str(include_str!(
        "../../../schemas/engine-install-lock.schema.json"
    ))
    .unwrap();
    let parsed = install::parse(&package().to_string()).unwrap();
    let document = serde_json::to_value(parsed).unwrap();
    let fields = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(fields(&document), fields(&schema["properties"]));
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(
        schema["properties"]["engine"]["enum"],
        json!(["sglang", "vllm", "llamacpp", "tensorfold"])
    );
    assert_eq!(schema["$defs"]["build"]["additionalProperties"], false);
    assert_eq!(
        schema["$defs"]["build"]["properties"]["env"]["additionalProperties"],
        false
    );
    let lock: StrictLock = serde_json::from_value(lock_for_package()).unwrap();
    let lock = serde_json::to_value(lock).unwrap();
    assert_eq!(fields(&lock), fields(&lock_schema["properties"]));
    assert_eq!(
        fields(&lock["artifacts"][0]),
        fields(&lock_schema["$defs"]["locked_artifact"]["properties"])
    );
    assert_eq!(
        lock_schema["$defs"]["locked_artifact"]["additionalProperties"],
        false
    );
    assert_eq!(
        fields(&document["install"]),
        fields(&schema["properties"]["install"]["properties"])
    );
    let source = install::parse(&source_spec().to_string())
        .unwrap()
        .source
        .unwrap();
    assert_eq!(
        fields(&serde_json::to_value(source).unwrap()),
        fields(&schema["$defs"]["source"]["properties"])
    );
    assert_eq!(schema["$defs"]["submodule"]["additionalProperties"], false);
}

fn source_spec() -> Value {
    let mut spec = package();
    spec.as_object_mut().unwrap().remove("package");
    spec["source"] = json!({
        "git":"https://example.invalid/source.git",
        "commit":"a".repeat(40),
        "submodules":[
            {"path":"third_party/kernels/nested","git":"https://example.invalid/nested.git","commit":"c".repeat(40)},
            {"path":"third_party/kernels","git":"https://example.invalid/kernels.git","commit":"b".repeat(40)}
        ]
    });
    spec["build"]["packages"] = json!([{"name":"build","version":"1.3.0","index":"primary"}]);
    spec
}

#[test] // T57 / ADR 0044: nested checkouts require explicit closed pins.
fn explicit_submodules_require_closed_full_pins_and_safe_unique_paths() {
    let base = source_spec();
    install::parse(&base.to_string()).unwrap();
    for (key, value) in [
        ("commit", json!("main")),
        ("commit", json!("abcdef")),
        ("commit", json!("A".repeat(40))),
        ("git", json!("file:///tmp/source")),
        (
            "git",
            json!("https://name:secret@example.invalid/source.git"),
        ),
        ("path", json!("../escape")),
        ("path", json!("/escape")),
        ("path", json!("third_party//nested")),
        ("path", json!("third_party/./nested")),
        ("path", json!("third_party/../nested")),
        ("path", json!("third_party\\nested")),
        ("path", json!("third_party/.git/objects")),
        ("path", json!("third_party/.GiT/objects")),
        ("recursive", json!(true)),
        ("command", json!(["sh"])),
    ] {
        let mut spec = base.clone();
        spec["source"]["submodules"][0][key] = value;
        assert!(install::parse(&spec.to_string()).is_err(), "{key}");
    }
    let mut spec = base.clone();
    spec["source"]["submodules"][1]["path"] = spec["source"]["submodules"][0]["path"].clone();
    assert!(install::parse(&spec.to_string()).is_err());
    let mut spec = base.clone();
    spec["source"]["submodules"] = json!(vec![base["source"]["submodules"][0].clone(); 129]);
    assert!(install::parse(&spec.to_string()).is_err());
    for field in ["requirements", "bootstrap", "script"] {
        let mut spec = base.clone();
        spec["install"][field] = json!("install.sh");
        assert!(install::parse(&spec.to_string()).is_err());
    }
    let mut spec = base;
    spec["install"] = json!({"only_binary":"true"});
    assert!(install::parse(&spec.to_string()).is_err());
}

#[test] // T57: material submodule pins and binary policy bind consent.
fn submodules_and_binary_policy_bind_plan_digest() {
    let base = source_spec();
    let original = digest(&base);
    for (pointer, value) in [
        ("/source/submodules/0/path", json!("third_party/other")),
        (
            "/source/submodules/0/git",
            json!("https://example.invalid/other.git"),
        ),
        ("/source/submodules/0/commit", json!("d".repeat(40))),
    ] {
        let mut spec = base.clone();
        *spec.pointer_mut(pointer).unwrap() = value;
        assert_ne!(original, digest(&spec), "{pointer}");
    }
    let mut changed = base.clone();
    changed["source"]["submodules"]
        .as_array_mut()
        .unwrap()
        .reverse();
    assert_ne!(original, digest(&changed));
    let mut changed = base.clone();
    changed["install"] = json!({"only_binary":true});
    assert_ne!(original, digest(&changed));
    changed["install"] = json!({"only_binary":false});
    assert_eq!(original, digest(&changed));
}

#[test] // T57 / SPEC §15.3: Git never follows repository configuration.
fn rendered_git_uses_isolated_config_explicit_bundles_and_parent_first_paths() {
    let plan = install::preview(&verified(&source_spec()), &host()).unwrap();
    assert_eq!(
        plan.downloads[0].destination,
        plan.destination.join("downloads/source.bundle")
    );
    for (index, submodule) in plan
        .spec
        .source
        .as_ref()
        .unwrap()
        .submodules
        .iter()
        .enumerate()
    {
        let download = &plan.downloads[index + 1];
        assert_eq!(download.origin, submodule.git);
        assert_eq!(download.identity, submodule.commit);
        assert_eq!(
            download.destination,
            plan.destination
                .join(format!("downloads/submodule-{index}.bundle"))
        );
    }
    let git = plan
        .invocations
        .iter()
        .filter(|i| i.argv[0] == "git")
        .collect::<Vec<_>>();
    for call in &git {
        for setting in [
            "core.hooksPath=/dev/null",
            "core.fsmonitor=false",
            "core.attributesFile=/dev/null",
            "core.autocrlf=false",
            "credential.helper=",
            "protocol.allow=never",
            "transfer.fsckObjects=true",
            "fetch.fsckObjects=true",
            "submodule.recurse=false",
            "fetch.recurseSubmodules=false",
        ] {
            assert!(call.argv.iter().any(|a| a == setting), "{setting}");
        }
        assert_eq!(call.env["GIT_CONFIG_GLOBAL"], "/dev/null");
        assert_eq!(call.env["GIT_CONFIG_SYSTEM"], "/dev/null");
        assert_eq!(call.env["GIT_CONFIG_NOSYSTEM"], "1");
        assert_eq!(call.env["GIT_CONFIG_COUNT"], "0");
        assert_eq!(call.env["GIT_ATTR_NOSYSTEM"], "1");
        assert!(!call
            .argv
            .iter()
            .any(|a| a == "submodule" || a.starts_with("https://")));
        if call.argv.iter().any(|a| a == "init") {
            assert!(call.argv.iter().any(|a| a == "--template="));
        }
        if call.argv.iter().any(|a| a == "fetch") {
            assert!(call.argv.iter().any(|a| a == "--no-recurse-submodules"));
            assert!(call.argv.iter().any(|a| a == "protocol.file.allow=always"));
        } else {
            assert!(!call.argv.iter().any(|a| a == "protocol.file.allow=always"));
        }
    }
    let parent = git
        .iter()
        .position(|i| {
            i.cwd.ends_with("source/third_party/kernels") && i.argv.iter().any(|a| a == "checkout")
        })
        .unwrap();
    let nested = git
        .iter()
        .position(|i| {
            i.cwd.ends_with("source/third_party/kernels/nested")
                && i.argv.iter().any(|a| a == "checkout")
        })
        .unwrap();
    assert!(parent < nested);
    let patched = install::preview(&install::load(&fixture()).unwrap(), &host()).unwrap();
    let apply = patched
        .invocations
        .iter()
        .find(|i| i.argv.iter().any(|a| a == "apply"))
        .unwrap();
    assert!(apply.argv.iter().any(|a| a == "--whitespace=error"));
    assert!(!apply.argv.iter().any(|a| [
        "--unidiff-zero",
        "--recount",
        "--ignore-whitespace",
        "--ignore-space-change"
    ]
    .contains(&a.as_str())));
}

#[test] // T57 / ADR 0044: pip uses one selected index, reports every install.
fn pip_install_reports_and_only_binary_never_replace_the_source_build() {
    let mut spec = source_spec();
    spec["install"] = json!({"only_binary":true});
    spec["package_indexes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"other","url":"https://example.invalid/other"}));
    spec["build"]["packages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"wheel","version":"0.45.1","index":"other"}));
    let plan = install::preview(&verified(&spec), &host()).unwrap();
    let calls = plan
        .invocations
        .iter()
        .filter(|i| i.argv.get(2).is_some_and(|a| a == "pip"))
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 3);
    for (index, call) in calls.iter().enumerate() {
        assert!(call.argv.iter().any(|a| a == "--disable-pip-version-check"));
        let report = call.argv.iter().position(|a| a == "--report").unwrap();
        assert_eq!(
            Path::new(&call.argv[report + 1]),
            plan.destination.join(format!("reports/{}.json", index + 1))
        );
        if index < 2 {
            assert!(!call.argv.iter().any(|a| a == "--extra-index-url"));
        }
        if index < 2 {
            assert!(call.argv.iter().any(|a| a == "--only-binary=:all:"));
            let selected = call.argv.iter().position(|a| a == "--index-url").unwrap();
            assert_eq!(
                call.argv[selected + 1],
                if index == 0 {
                    "https://example.invalid/simple"
                } else {
                    "https://example.invalid/other"
                }
            );
        } else {
            assert!(!call
                .argv
                .iter()
                .any(|a| a == "--no-index" || a == "--no-deps"));
            assert!(call.argv.iter().any(|a| a == "--only-binary=:all:"));
            assert!(call.argv.iter().any(|a| a == "--extra-index-url"));
            assert!(call.argv.iter().any(|a| a == "@built-wheel:vllm"));
        }
    }
    let build = plan
        .invocations
        .iter()
        .find(|i| i.argv.get(2).is_some_and(|a| a == "build"))
        .unwrap();
    assert!(build.argv.iter().any(|a| a == "--wheel"));
    assert!(!build
        .argv
        .iter()
        .any(|a| a == "--only-binary=:all:" || a == "--report"));
    let plain = install::preview(&verified(&package()), &host()).unwrap();
    assert!(!plain.spec.install.only_binary);
    assert!(!plain
        .invocations
        .iter()
        .any(|i| i.argv.iter().any(|a| a == "--only-binary=:all:")));
    let mut binary = package();
    binary["install"] = json!({"only_binary":true});
    let binary = install::preview(&verified(&binary), &host()).unwrap();
    assert!(binary
        .invocations
        .iter()
        .any(|i| i.argv.iter().any(|a| a == "--only-binary=:all:")));
    let decoded: InstallPlan = serde_json::from_slice(&serde_json::to_vec(&plan).unwrap()).unwrap();
    assert_eq!(decoded.digest, plan.digest);
}

#[test] // T56 / ADR 0044 §3: operation, final destination and environment bind consent.
fn operation_confirmation_binds_final_paths_and_complete_environment() {
    let parsed = verified(&package());
    let facts = host();
    let unbound = install::preview(&parsed, &facts).unwrap();
    let first = install::preview_for_operation(&parsed, &facts, "install-one").unwrap();
    let second = install::preview_for_operation(&parsed, &facts, "install-two").unwrap();
    assert_eq!(unbound.operation, None);
    assert_eq!(first.operation.as_deref(), Some("install-one"));
    assert_eq!(first.destination, facts.install_root.join("install-one"));
    assert_ne!(first.digest, unbound.digest);
    assert_ne!(first.digest, second.digest);
    assert_eq!(
        first.digest,
        install::preview_for_operation(&parsed, &facts, "install-one")
            .unwrap()
            .digest
    );
    for call in &first.invocations {
        assert_eq!(
            call.env["HOME"],
            first.destination.join("home").to_str().unwrap()
        );
        assert_eq!(call.env["LANG"], "C.UTF-8");
        assert!(!call.cwd.starts_with(&unbound.destination));
        assert!(!call
            .argv
            .iter()
            .any(|a| a.contains(unbound.destination.to_str().unwrap())));
        assert!(!call
            .env
            .values()
            .any(|v| v.contains(unbound.destination.to_str().unwrap())));
    }
    for operation in ["", ".", "..", "../escape", "a/b", "a:b", "a\nb"] {
        assert!(install::preview_for_operation(&parsed, &facts, operation).is_err());
    }
    assert!(first.warnings.iter().any(|w| w.contains("setsid")));
}

#[test] // T56 / SPEC §15.3: PATH is host-selected, normalized and digest-bound.
fn tool_directories_render_exact_path_and_reject_ambiguous_entries() {
    let parsed = verified(&package());
    let mut facts = host();
    facts.tool_directories = vec!["/opt/toolchain/bin".into(), "/usr/bin".into()];
    let plan = install::preview(&parsed, &facts).unwrap();
    for call in &plan.invocations {
        assert_eq!(call.env["PATH"], "/opt/toolchain/bin:/usr/bin");
    }
    for path in [
        "relative",
        "/opt/../bin",
        "/opt/./bin",
        "/opt//bin",
        "/opt/bin:/bin",
        "/opt/bin\n",
    ] {
        facts.tool_directories = vec![path.into()];
        assert!(install::preview(&parsed, &facts).is_err(), "{path:?}");
    }
    let tmp = tempfile::tempdir().unwrap();
    let parsed = install::load(&strict_spec(tmp.path(), &lock_for_package())).unwrap();
    facts.cgroup_available = true;
    facts.strict_sandbox_available = true;
    facts.tool_directories = vec!["/opt/toolchain/bin".into()];
    assert!(install::preview(&parsed, &facts)
        .unwrap_err()
        .to_string()
        .contains("unreachable"));
    facts.tool_directories = vec!["/usr/bin".into()];
    assert!(install::preview(&parsed, &facts).is_ok());
}

#[cfg(unix)]
#[test] // T56 / ADR 0044 §2: measured tool paths must be protected existing directories.
fn tool_directory_preflight_checks_type_owner_permissions_and_sandbox() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let tmp = tempfile::tempdir().unwrap();
    let tools = tmp.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    std::fs::set_permissions(&tools, std::fs::Permissions::from_mode(0o755)).unwrap();
    let uid = std::fs::metadata(&tools).unwrap().uid();
    let mut facts = host();
    facts.tool_directories = vec![tools.clone()];
    install::validate_tool_directories(&facts, uid, Mode::Standard).unwrap();
    assert!(install::validate_tool_directories(&facts, uid, Mode::Strict).is_err());
    if uid != 0 {
        assert!(
            install::validate_tool_directories(&facts, uid.wrapping_add(1), Mode::Standard)
                .is_err()
        );
    }
    for mode in [0o775, 0o777, 0o757] {
        std::fs::set_permissions(&tools, std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(install::validate_tool_directories(&facts, uid, Mode::Standard).is_err());
    }
    std::fs::set_permissions(&tools, std::fs::Permissions::from_mode(0o755)).unwrap();
    facts.tool_directories = vec![tmp.path().join("missing")];
    assert!(install::validate_tool_directories(&facts, uid, Mode::Standard).is_err());
    let file = tmp.path().join("file");
    std::fs::write(&file, b"not a directory").unwrap();
    facts.tool_directories = vec![file];
    assert!(install::validate_tool_directories(&facts, uid, Mode::Standard).is_err());
}

#[test] // T56 / SPEC §15.3: transport rendering must agree with parsed URL policy.
fn origins_reject_controls_and_backslashes_and_render_canonical_urls() {
    for url in [
        " https://example.invalid/simple",
        "https://example.invalid/simple ",
        "https://exa\tmple.invalid/simple",
        "https://example.invalid/\nsimple",
        "https://example.invalid\\other/simple",
    ] {
        let mut spec = package();
        spec["package_indexes"][0]["url"] = json!(url);
        assert!(install::parse(&spec.to_string()).is_err(), "{url:?}");
    }
    let mut spec = package();
    spec["package_indexes"][0]["url"] = json!("https://EXAMPLE.invalid:443/simple");
    let plan = install::preview(&verified(&spec), &host()).unwrap();
    assert_eq!(plan.downloads[0].origin, "https://example.invalid/simple");
    assert!(plan.invocations.iter().any(|call| call
        .argv
        .windows(2)
        .any(|a| { a[0] == "--index-url" && a[1] == "https://example.invalid/simple" })));
    let remote = install::secure_git_argv();
    assert!(!remote.iter().any(|a| a == "protocol.file.allow=always"));
    assert!(remote.iter().any(|a| a == "transfer.fsckObjects=true"));
    assert!(remote.iter().any(|a| a == "fetch.fsckObjects=true"));
}

#[test] // T56 / ADR 0044 §2: private mirrors need explicit, digest-bound host policy.
fn origins_and_resolved_addresses_default_to_public_only() {
    let mut facts = host();
    for url in [
        "https://127.0.0.1/simple",
        "https://127.1/simple",
        "https://10.0.0.1/simple",
        "https://172.16.0.1/simple",
        "https://192.168.0.1/simple",
        "https://169.254.169.254/simple",
        "https://0.0.0.0/simple",
        "https://localhost/simple",
        "https://service.localhost./simple",
        "https://[::1]/simple",
        "https://[fc00::1]/simple",
        "https://[fe80::1]/simple",
        "https://[::ffff:127.0.0.1]/simple",
    ] {
        assert!(
            install::remote_origin_allowed(url, &facts).is_err(),
            "{url}"
        );
        let mut spec = package();
        spec["package_indexes"][0]["url"] = json!(url);
        assert!(install::preview(&verified(&spec), &facts).is_err(), "{url}");
    }
    for address in ["127.0.0.1", "10.0.0.1", "169.254.1.1", "::1", "fc00::1"] {
        assert!(install::validate_origin_address(
            "https://mirror.invalid/simple",
            address.parse().unwrap(),
            &facts
        )
        .is_err());
    }
    install::validate_origin_address(
        "https://example.invalid/simple",
        "8.8.8.8".parse().unwrap(),
        &facts,
    )
    .unwrap();
    facts.allowed_mirror_origins = vec!["https://mirror.invalid".into()];
    install::validate_origin_address(
        "https://mirror.invalid/simple",
        "10.0.0.1".parse().unwrap(),
        &facts,
    )
    .unwrap();
    assert!(install::validate_origin_address(
        "https://mirror.invalid:8443/simple",
        "10.0.0.1".parse().unwrap(),
        &facts
    )
    .is_err());
    facts.allowed_mirror_origins = vec!["https://127.0.0.1".into()];
    assert!(install::remote_origin_allowed("https://127.0.0.1/simple", &facts).is_ok());
    facts.allowed_mirror_origins = vec!["https://mirror.invalid/path".into()];
    assert!(install::remote_origin_allowed("https://example.invalid/simple", &facts).is_err());
}

#[test] // T56 / ADR 0044 §2: wheel identity is checked before any declared install.
fn artifact_wheel_identity_inspection_is_rendered_before_pip() {
    let mut spec = package();
    spec["package"]["artifact"] = json!({
        "url":"https://example.invalid/engine.whl", "bytes":100, "sha256":"a".repeat(64)
    });
    spec["build"]["packages"] = json!([{
        "name":"build", "version":"1.2.3", "index":"primary", "artifact":{
            "url":"https://example.invalid/build.whl", "bytes":100, "sha256":"b".repeat(64)
        }
    }]);
    let plan = install::preview(&verified(&spec), &host()).unwrap();
    let first_pip = plan
        .invocations
        .iter()
        .position(|i| i.argv.iter().any(|a| a == "pip"))
        .unwrap();
    let inspections = plan
        .invocations
        .iter()
        .enumerate()
        .filter(|(_, i)| {
            i.argv
                .iter()
                .any(|a| a == install::WHEEL_METADATA_INSPECTION)
        })
        .collect::<Vec<_>>();
    assert_eq!(inspections.len(), 2);
    for ((position, call), (name, version, filename)) in inspections.iter().zip([
        ("vllm", "0.30.0", "vllm/engine.whl"),
        ("build", "1.2.3", "build/build.whl"),
    ]) {
        assert!(*position < first_pip);
        assert_eq!(&call.argv[1..5], ["-I", "-S", "-B", "-c"]);
        assert_eq!(
            call.argv[6],
            plan.destination
                .join("downloads")
                .join(filename)
                .to_str()
                .unwrap()
        );
        assert_eq!(call.argv[7], name);
        assert_eq!(call.argv[8], version);
    }
    let tmp = tempfile::tempdir().unwrap();
    let parsed = install::load(&strict_spec(tmp.path(), &lock_for_package())).unwrap();
    let mut facts = host();
    facts.cgroup_available = true;
    facts.strict_sandbox_available = true;
    let plan = install::preview(&parsed, &facts).unwrap();
    let inspections = plan
        .invocations
        .iter()
        .filter(|i| {
            i.argv
                .iter()
                .any(|a| a == install::WHEEL_METADATA_INSPECTION)
        })
        .collect::<Vec<_>>();
    assert_eq!(inspections.len(), 1);
    assert_eq!(inspections[0].argv[7], "vllm");
    assert_eq!(inspections[0].argv[8], "0.30.0");
    assert!(inspections[0].argv[6].ends_with("/vllm-0.30.0-py3-none-any.whl"));
}

#[test] // T56 / SPEC §15.3: origin policy covers every declared and locked fetch.
fn private_origins_are_checked_beyond_package_indexes() {
    let facts = host();
    let parsed = verified(&source_spec());
    for submodule in [false, true] {
        let mut changed = parsed.clone();
        let source = changed.document.source.as_mut().unwrap();
        if submodule {
            source.submodules[0].git = "https://127.0.0.1/nested.git".into();
        } else {
            source.git = "https://127.0.0.1/source.git".into();
        }
        assert!(install::preview(&changed, &facts).is_err());
    }
    let mut spec = package();
    spec["package"]["artifact"] = json!({
        "url":"https://10.0.0.1/engine.whl", "bytes":100, "sha256":"a".repeat(64)
    });
    assert!(install::preview(&verified(&spec), &facts).is_err());
    spec["package"].as_object_mut().unwrap().remove("artifact");
    spec["build"]["packages"] = json!([{
        "name":"build", "version":"1.2.3", "index":"primary", "artifact":{
            "url":"https://10.0.0.1/build.whl", "bytes":100, "sha256":"b".repeat(64)
        }
    }]);
    assert!(install::preview(&verified(&spec), &facts).is_err());
    let tmp = tempfile::tempdir().unwrap();
    let mut lock = lock_for_package();
    lock["artifacts"][0]["url"] = json!("https://169.254.169.254/engine.whl");
    let parsed = install::load(&strict_spec(tmp.path(), &lock)).unwrap();
    let mut strict_facts = facts;
    strict_facts.cgroup_available = true;
    strict_facts.strict_sandbox_available = true;
    assert!(install::preview(&parsed, &strict_facts).is_err());
    strict_facts.allowed_mirror_origins = vec!["https://169.254.169.254".into()];
    assert!(install::preview(&parsed, &strict_facts).is_ok());
}
