//! SPEC §§8.2, 15.3, 17 / ADR 0042: the real CLI reads only local inputs.
mod support;

use std::path::Path;
use std::process::Output;

use keystone_cli::grammar::{parse, Command};
use serde_json::{json, Value};

const TARGET: &str = "example/target@0123456789abcdef0123456789abcdef01234567";

fn catalog() -> Value {
    json!({
        "schema_version": 1, "kind": "drafters",
        "entries": [{
            "id": "plain", "engine": "vllm", "engine_build": "0.32.0 test fixture",
            "method": "none", "target": {"hf": TARGET},
            "lineage": {"base": {"hf": TARGET}, "relationship": "none",
                "evidence": ["https://example.invalid/source"]},
            "deployment": {"name": "catalog-test", "engine": "vllm",
                "model": {"hf": TARGET}, "speculation": "off", "lmcache": "off",
                "residency": "restart_only", "resources": {"gpu": "10GiB", "ram": "0B"},
                "engine_config": {"memory": {"kv_cache": "4GiB"}}}
        }], "measurements": []
    })
}

fn host(root: &Path) -> Value {
    let golden: Value = serde_json::from_str(include_str!(
        "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let mut host = golden["input"]["host"].clone();
    host["state_dir"] = json!(root.join("role-state"));
    host["identity_dir"] = json!(root.join("role-state/identity"));
    host
}

fn run(root: &Path, args: &[&str]) -> Output {
    support::keystone()
        .env("KEYSTONE_STATE_DIR", root.join("must-not-exist"))
        .args(args)
        .output()
        .unwrap()
}

fn success(output: &Output) -> &str {
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    std::str::from_utf8(&output.stdout).unwrap()
}

// T01: explicit local commands cannot carry activation or selection flags.
#[test]
fn catalog_grammar_requires_an_entry_and_host_to_generate() {
    assert!(matches!(
        parse(["keystone", "show", "drafters", "--file", "drafters.yaml"]),
        Ok(Command::ShowDrafters { .. })
    ));
    assert!(matches!(
        parse([
            "keystone",
            "compare",
            "drafters",
            "--file",
            "drafters.yaml",
            "--scope",
            "scope.yaml"
        ]),
        Ok(Command::CompareDrafters { scope: Some(_), .. })
    ));
    assert!(parse([
        "keystone",
        "generate",
        "deployment",
        "--catalog",
        "drafters.yaml",
        "--entry",
        "plain"
    ])
    .is_err());
    assert!(parse([
        "keystone",
        "show",
        "drafters",
        "--file",
        "drafters.yaml",
        "--activate"
    ])
    .is_err());
}

// T03: missing or invalid catalog input never generates state or a fallback.
#[test]
fn offline_reads_show_validate_and_compare_without_state() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("drafters.yaml");
    let original = catalog().to_string();
    std::fs::write(&file, &original).unwrap();
    for action in ["show", "validate", "compare"] {
        let output = run(
            dir.path(),
            &[
                action,
                "drafters",
                "--file",
                file.to_str().unwrap(),
                "--json",
            ],
        );
        let value: Value = serde_json::from_str(success(&output)).unwrap();
        if action == "validate" {
            assert_eq!(value["valid"], true);
        }
        if action == "show" {
            assert_eq!(value["entries"][0]["id"], "plain");
        }
    }
    assert!(!dir.path().join("must-not-exist").exists());
    assert_eq!(std::fs::read_to_string(file).unwrap(), original);
    let missing = run(
        dir.path(),
        &["show", "drafters", "--file", "absent.yaml", "--json"],
    );
    assert_eq!(missing.status.code(), Some(2));
}

// T51: default text retains each row, missing baseline and unmeasured metrics.
#[test]
fn text_catalog_views_preserve_measurements_and_unknowns() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("drafters.yaml");
    let mut data = catalog();
    data["measurements"] = json!([{
        "id":"serial-observation", "entry":"plain",
        "scope":{"engine_build":"0.32.0 test fixture", "device":"one test GPU",
            "context":"short prompts", "concurrency":1, "workload":"chat",
            "launch_settings":{}, "cache":"cold", "uncertainty":"not reported"},
        "metrics":{"decode_tps":42.0}, "source":"https://example.invalid/results",
        "quality":"not assessed"
    }]);
    std::fs::write(&file, data.to_string()).unwrap();
    for action in ["show", "compare"] {
        let output = run(
            dir.path(),
            &[action, "drafters", "--file", file.to_str().unwrap()],
        );
        let text = success(&output);
        for expected in [
            "serial-observation",
            "plain",
            "Baseline",
            "Aggregate tokens/s",
            "Time to first token (s)",
            "Peak memory (GiB)",
            "unknown",
            "42",
            "not assessed",
            "https://example.invalid/results",
        ] {
            assert!(
                text.contains(expected),
                "{action}: missing {expected}: {text}"
            );
        }
        for label in [
            "Baseline",
            "Aggregate tokens/s",
            "Time to first token (s)",
            "Peak memory (GiB)",
        ] {
            assert!(
                text.lines()
                    .any(|line| line.trim_start().starts_with(label) && line.contains("unknown")),
                "{action}: {label} must be unknown: {text}"
            );
        }
        if action == "compare" {
            for expected in [
                TARGET,
                "Drafter",
                "Engine build",
                "Scope",
                "Outcome",
                "unknown",
            ] {
                assert!(text.contains(expected), "missing {expected}: {text}");
            }
        }
    }
}

// T51: a declared drafter never bypasses the host's method-option approval.
#[test]
fn drafted_generation_requires_host_speculative_config_approval() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("drafters.yaml");
    let host_file = dir.path().join("policy.yaml");
    let mut data = catalog();
    let mut drafted = data["entries"][0].clone();
    drafted["id"] = json!("drafted");
    drafted["method"] = json!("dflash");
    let pin = json!({"hf":format!("example/drafter@{}", "b".repeat(40))});
    drafted["drafter"] = pin.clone();
    drafted["lineage"]["relationship"] = json!("trained_for");
    drafted["deployment"]
        .as_object_mut()
        .unwrap()
        .remove("speculation");
    drafted["deployment"]["model"]["draft"] = pin;
    drafted["deployment"]["engine_config"]["accept_extra_args"] = json!(true);
    drafted["deployment"]["engine_config"]["extra_args"] = json!([
        "--speculative-config",
        "{\"method\":\"dflash\",\"num_speculative_tokens\":4}"
    ]);
    data["entries"].as_array_mut().unwrap().push(drafted);
    let mut policy = host(dir.path());
    policy["runtime_profiles"]["local"]["security"]["approved_options"] = json!([]);
    std::fs::write(&file, data.to_string()).unwrap();
    std::fs::write(&host_file, policy.to_string()).unwrap();
    let output = run(
        dir.path(),
        &[
            "generate",
            "deployment",
            "--catalog",
            file.to_str().unwrap(),
            "--entry",
            "drafted",
            "--host",
            host_file.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("--speculative-config") && error.contains("approv"),
        "{error}"
    );
}

// T03 T14 T23: generation reuses ordinary memory/security resolution and
// prints a deployable document, never bypassing host policy or submitting it.
#[test]
fn generation_is_plain_yaml_and_refuses_ordinary_host_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("drafters.yaml");
    let host_file = dir.path().join("policy.yaml");
    std::fs::write(&file, catalog().to_string()).unwrap();
    let mut policy = host(dir.path());
    std::fs::write(&host_file, policy.to_string()).unwrap();
    let args = [
        "generate",
        "deployment",
        "--catalog",
        file.to_str().unwrap(),
        "--entry",
        "plain",
        "--host",
        host_file.to_str().unwrap(),
    ];
    let generated = run(dir.path(), &args);
    let document =
        keystone_config::parse_strict(keystone_config::ConfigKind::Deployment, success(&generated))
            .unwrap();
    assert_eq!(document["speculation"], "off");
    assert_eq!(document["name"], "catalog-test");
    assert!(document["model"].get("draft").is_none());
    let generated_file = dir.path().join("selected.yaml");
    std::fs::write(&generated_file, success(&generated)).unwrap();
    let checked = run(
        dir.path(),
        &[
            "validate",
            "config",
            "--file",
            generated_file.to_str().unwrap(),
            "--host",
            host_file.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(
        serde_json::from_str::<Value>(success(&checked)).unwrap()["valid"],
        true
    );
    policy["runtime_profiles"]["local"]["args"] = json!([
        "--speculative-config",
        "{\"method\":\"mtp\",\"num_speculative_tokens\":1}"
    ]);
    std::fs::write(&host_file, policy.to_string()).unwrap();
    let conflicted = run(dir.path(), &args);
    assert_eq!(conflicted.status.code(), Some(2));
    assert!(conflicted.stdout.is_empty());
    assert!(!dir.path().join("must-not-exist").exists());
    policy["runtime_profiles"]["local"]["args"] = json!([]);
    let mut oversized = catalog();
    oversized["entries"][0]["deployment"]["engine_config"]["memory"]["request"] = json!("1GiB");
    oversized["entries"][0]["deployment"]["resources"]["gpu"] = json!("1GiB");
    std::fs::write(&file, oversized.to_string()).unwrap();
    std::fs::write(&host_file, policy.to_string()).unwrap();
    let too_large = run(dir.path(), &args);
    assert!(!too_large.status.success());
    assert!(too_large.stdout.is_empty());
    let error = String::from_utf8_lossy(&too_large.stderr);
    assert!(
        error.contains("engine_config.memory.kv_cache")
            && error.contains("KV cache exceeds the memory request"),
        "{error}"
    );
}

// T03 T51: an offline deployment check must not defer a known contradiction
// until a host is available.
#[test]
fn ordinary_offline_validation_refuses_invalid_speculation_intent() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("deployment.yaml");
    for declaration in [
        json!({"name": "plain", "engine": "vllm", "model": {"hf": TARGET}, "speculation": "on"}),
        json!({"name": "plain", "engine": "vllm", "model": {"hf": TARGET, "draft": {"hf": TARGET}}, "speculation": "off"}),
    ] {
        std::fs::write(&file, declaration.to_string()).unwrap();
        let output = run(
            dir.path(),
            &[
                "validate",
                "config",
                "--file",
                file.to_str().unwrap(),
                "--json",
            ],
        );
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains("speculation"));
    }
}

// T03 T51: retained measurements never advertise unsupported generation.
#[test]
fn measured_only_entries_are_not_generation_candidates() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("drafters.yaml");
    let mut data = catalog();
    data["entries"][0]["availability"] = json!("measured_only");
    data["entries"][0]["unavailable_reason"] =
        json!("not supported by the declared-source adapter");
    data["entries"][0]
        .as_object_mut()
        .unwrap()
        .remove("deployment");
    std::fs::write(&file, data.to_string()).unwrap();
    let output = run(
        dir.path(),
        &[
            "generate",
            "deployment",
            "--catalog",
            file.to_str().unwrap(),
            "--entry",
            "plain",
            "--host",
            "unused-policy.yaml",
            "--json",
        ],
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("not supported by the declared-source adapter"));
    assert!(!dir.path().join("must-not-exist").exists());
}
