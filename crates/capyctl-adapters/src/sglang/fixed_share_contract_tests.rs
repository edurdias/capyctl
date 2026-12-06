//! SPEC §8.2 / ADR 0014 A25 / T52: production Rust launches cross the real
//! protected Python boundaries on CPU. This does not qualify a native engine.

use super::{frozen_from_effective, SglangAdapter, SglangLaunch};
use crate::protected::ProtectedLaunchDescriptors;
use crate::traits::{
    EngineAdapter, OwnedProcessLaunch, RenderedCommand, RuntimeAction, RuntimeCommand, RuntimeError,
};
use crate::vllm::{plan_from_effective, render_command};
use capyctl_config::effective::{
    decode_effective_snapshot, resolve_effective_with_checkpoint, CheckpointFacts,
    EffectiveDeployment,
};
use capyctl_domain::completion::{
    ExecutionIdentities, Presence, ProcessIdentity, StepExecutionContext, TransitionToken,
};
use capyctl_domain::launch::{LaunchSettings, NativeLaunch};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, Write};
use std::os::fd::FromRawFd;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BINDING: &str = "01K00000000000000000000001";
const INCARNATION: &str = "01K00000000000000000000002";
const SHARE_UNITS: i64 = 7_812_345_678;
const TOTAL: i64 = 128 << 30;

// Capture the actual Initialize builder's command and private descriptors, then
// refuse the spawn. No engine, listener, readiness loop or test-only export.
#[derive(Default)]
struct CaptureLaunch(Mutex<Option<Value>>);

impl OwnedProcessLaunch for CaptureLaunch {
    fn spawn_durable(&self, _: &str, _: &RenderedCommand) -> Result<ProcessIdentity, RuntimeError> {
        panic!("SGLang must use protected descriptors")
    }

    fn spawn_durable_protected(
        &self,
        _: &str,
        command: &RenderedCommand,
        descriptors: &ProtectedLaunchDescriptors,
    ) -> Result<ProcessIdentity, RuntimeError> {
        let mut contents = serde_json::Map::new();
        for fd in descriptors.numbers() {
            let duplicate = nix::unistd::dup(fd).unwrap();
            // SAFETY: dup returned a new descriptor owned by this File.
            let mut file = unsafe { std::fs::File::from_raw_fd(duplicate) };
            let mut bytes = String::new();
            file.read_to_string(&mut bytes).unwrap();
            file.rewind().unwrap();
            contents.insert(fd.to_string(), json!(bytes));
        }
        *self.0.lock().unwrap() = Some(json!({
            "engine": "sglang", "argv": command.argv, "descriptors": contents,
        }));
        Err(RuntimeError::Unsupported)
    }

    fn present(&self, _: &ProcessIdentity) -> Presence {
        panic!("capture never starts an engine")
    }

    fn observe_group(&self, _: &ProcessIdentity) -> Result<Vec<ProcessIdentity>, RuntimeError> {
        panic!("capture never starts an engine")
    }

    fn terminate_owned(&self, _: &[ProcessIdentity], _: Duration) -> Result<(), RuntimeError> {
        panic!("capture never starts an engine")
    }
}

fn resolved(
    engine: &str,
    discrete: bool,
    startup: Option<i64>,
    inkling: bool,
    fixed_share: bool,
) -> (tempfile::TempDir, EffectiveDeployment) {
    let source: Value = serde_json::from_str(if engine == "sglang" {
        include_str!("../../../capyctl-config/tests/fixtures/effective-sglang-golden.json")
    } else {
        include_str!("../../../capyctl-config/tests/fixtures/f2-deployment.json")
    })
    .unwrap();
    let source = if engine == "sglang" {
        &source["input"]
    } else {
        &source
    };
    let mut deployment = source["deployment"].clone();
    let mut host = source["host"].clone();
    let root = tempfile::tempdir().unwrap();
    let checkpoint = root.path().join("model");
    std::fs::create_dir(&checkpoint).unwrap();
    let config = if inkling {
        include_str!("../../../capyctl-config/src/context_fit/sglang_pool/inkling_config.json")
            .to_owned()
    } else {
        json!({
            "num_hidden_layers": 32, "num_attention_heads": 32, "hidden_size": 4096,
            "max_position_embeddings": 32768, "torch_dtype": "bfloat16",
        })
        .to_string()
    };
    std::fs::write(checkpoint.join("config.json"), config).unwrap();
    std::fs::write(checkpoint.join("tokenizer.json"), "{}").unwrap();
    host["model_store"]["path"] = json!(root.path());
    deployment["model"]["path"] = json!(checkpoint);
    deployment["residency"] = json!("restart_only");
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["engine_config"] = json!({
        "context_length": if inkling { 262_144 } else { 4096 },
        "memory": if fixed_share { json!({"share": 0.7812345678}) }
                  else { json!({"request": "16GiB", "kv_cache": "4GiB"}) },
    });
    if let Some(startup) = startup {
        deployment["engine_config"]["memory"]["startup"] = json!(format!("{startup}B"));
    }
    host["runtime_profiles"]["local"]["args"] = json!([]);
    if discrete {
        host["resource_policy"]["domains"] = json!({
            "system": {"memory": "distinct", "managed_limit": "120GiB",
                       "free_reserve": "8GiB", "parked_limit": "60GiB"},
            "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "120GiB",
                     "free_reserve": "8GiB", "parked_limit": "60GiB"},
        });
        host["resource_policy"]["devices"] =
            json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
    } else {
        host["resource_policy"]["domains"]["unified"]["managed_limit"] =
            json!(if inkling { "240GiB" } else { "120GiB" });
        host["resource_policy"]["domains"]["unified"]["free_reserve"] = json!("8GiB");
    }
    if inkling {
        deployment["engine_config"]["dtype"] = json!("bfloat16");
        deployment["engine_config"]["kv_cache_dtype"] = json!("bfloat16");
        deployment["engine_config"]["max_concurrent_requests"] = json!(48);
        deployment["engine_config"]["sglang"] =
            json!({"reasoning_parser": "inkling", "tool_call_parser": "inkling2"});
        deployment["engine_config"]["accept_extra_args"] = json!(true);
        deployment["engine_config"]["extra_args"] = json!([
            "--page-size",
            "128",
            "--speculative-algorithm",
            "DSPARK",
            "--speculative-num-draft-tokens",
            "8",
        ]);
    }
    let effective = resolve_effective_with_checkpoint(
        &deployment,
        &host,
        CheckpointFacts {
            weights_bytes: Some(if inkling { 20 << 30 } else { 2 << 30 }),
            state_slot_bytes: inkling.then_some(2_506_752),
            unified_total_bytes: (!discrete).then_some(if inkling { 256 << 30 } else { TOTAL }),
            ..Default::default()
        },
    )
    .unwrap();
    // Persisted revisions revalidate existing startup provenance before launch.
    let encoded = serde_json::to_string(&effective).unwrap();
    let decoded = decode_effective_snapshot(&encoded).unwrap();
    assert_eq!(decoded, effective);
    let effective = decoded;
    let effective = if discrete {
        effective
            .with_device_total(|index| (index == 0).then_some(TOTAL))
            .unwrap()
    } else {
        effective
    };
    (root, effective)
}

async fn sglang_case(effective: &EffectiveDeployment, startup: Option<i64>) -> Value {
    let frozen = frozen_from_effective(
        effective,
        BINDING,
        INCARNATION,
        "127.0.0.1:8123",
        "toy".into(),
        "secret://inference".into(),
        "secret://admin".into(),
    )
    .unwrap();
    let public = SglangLaunch::from_frozen(&frozen).unwrap();
    let memory = &public.public_metadata()["settings"]["memory"];
    assert_eq!(
        memory.get("declared_peak_bytes").cloned(),
        startup.map(|peak| json!(peak))
    );
    let mut keys = vec![
        "request_bytes",
        "kv_cache_bytes",
        "margin_bytes",
        "static_bytes",
    ];
    if frozen.settings().memory.device_total_bytes.is_some() {
        keys.push("device_total_bytes");
    }
    if frozen.settings().static_allowance_bytes.is_some() {
        keys.push("static_allowance_bytes");
    }
    if let Some(share) = frozen.settings().memory.share {
        keys.push("share");
        assert_eq!(memory["share"]["units"], json!(SHARE_UNITS));
        assert_eq!(memory["share"]["total_bytes"], json!(share.total_bytes));
        assert!(public.public_metadata()["settings"]["max_total_tokens"].is_null());
        assert!(public.public_metadata()["settings"]
            .get("max_mamba_cache_size")
            .is_none());
    }
    if startup.is_some() {
        keys.push("declared_peak_bytes");
    }
    keys.sort_unstable();
    let mut actual: Vec<_> = memory
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    actual.sort_unstable();
    assert_eq!(actual, keys);
    if let Some(startup) = startup {
        assert_eq!(memory["request_bytes"], json!(startup));
        assert_eq!(memory["declared_peak_bytes"], json!(startup));
        assert_eq!(memory["margin_bytes"], json!(0));
    }
    // Existing provenance survives snapshots; the new boundary field is not a
    // snapshot field and must not change the pre-existing settings-only digest.
    let encoded = serde_json::to_vec(frozen.settings()).unwrap();
    assert_eq!(
        frozen.metadata().rendered_settings_digest,
        hex::encode(Sha256::digest(&encoded))
    );
    let snapshot: Value = serde_json::from_slice(&encoded).unwrap();
    assert!(snapshot["memory"].get("declared_peak_bytes").is_none());
    capture_sglang(frozen).await
}

async fn capture_sglang(frozen: NativeLaunch) -> Value {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let command = RuntimeCommand {
        action: RuntimeAction::Initialize,
        context: StepExecutionContext {
            token: TransitionToken {
                deployment_id: "01K00000000000000000000003".into(),
                revision: 1,
                generation: 1,
                operation_id: "01K00000000000000000000004".into(),
                step_id: "01K00000000000000000000005".into(),
            },
            binding_id: BINDING.into(),
            incarnation: INCARNATION.into(),
            issued_at_ms: now - 1,
            deadline_ms: now + 30_000,
            identities: ExecutionIdentities::OwnedLaunch,
            completion_target: None,
            grant_id: Some("fixed-share-contract".into()),
            launch_settings: Some(LaunchSettings::Sglang(frozen.settings().clone())),
        },
    };
    let capture = Arc::new(CaptureLaunch::default());
    let adapter = SglangAdapter::from_frozen(&frozen, None)
        .unwrap()
        .with_credentials(
            format!("inference-{}", std::process::id()),
            format!("admin-{}", std::process::id()),
        )
        .with_launch(frozen)
        .with_tools(capture.clone())
        .with_wrapper(Path::new("/usr/bin/true").canonicalize().unwrap())
        .with_session("01K00000000000000000000006");
    assert!(matches!(
        adapter.execute_persisted(&command).await,
        Err(RuntimeError::Unsupported)
    ));
    let captured = capture.0.lock().unwrap().take();
    captured.expect("Initialize must reach the protected launch boundary")
}

fn vllm_case(effective: &EffectiveDeployment) -> Value {
    let plan = plan_from_effective(
        effective,
        8123,
        "/home/me/engine.log".into(),
        "/home/me/runtime".into(),
    )
    .unwrap();
    let rendered = render_command(&plan).unwrap();
    assert!(rendered
        .argv
        .windows(2)
        .any(|pair| pair == ["--gpu-memory-utilization", "0.7812345678"]));
    assert!(!rendered
        .argv
        .iter()
        .any(|arg| arg == "--kv-cache-memory-bytes"));
    // Both Rust's production renderer and Python's protected checker own shares.
    for raw in [
        vec!["--gpu-memory-utilization", "0.2"],
        vec!["--gpu-memory-utilization=0.2"],
        vec!["--gpu_memory_utilization", "0.2"],
    ] {
        let mut contradictory = plan.clone();
        contradictory.extra_args = raw.into_iter().map(str::to_owned).collect();
        assert!(render_command(&contradictory).is_err());
    }
    json!({"engine": "vllm", "argv": rendered.argv})
}

fn python_contract(cases: &[Value]) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let mut child = Command::new("python3")
        .args(["-I", "-S", "-B"])
        .arg(root.join("runtime/tests/fixed_share_contract.py"))
        .arg(&root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    serde_json::to_writer(child.stdin.as_mut().unwrap(), cases).unwrap();
    child.stdin.take().unwrap().flush().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "Python contract failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let checked: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(checked["accepted"], json!(cases.len()));
    assert!(checked["rejected"].as_u64().unwrap() >= 30);
}

#[tokio::test]
async fn t52_fixed_share_contract_matrix_crosses_protected_python_boundaries() {
    let mut cases = Vec::new();
    let ceiling =
        ((i128::from(TOTAL) * i128::from(SHARE_UNITS) + 9_999_999_999) / 10_000_000_000) as i64;
    for engine in ["sglang", "vllm"] {
        for discrete in [false, true] {
            for startup in [None, Some(95_563_022_336), Some(112 << 30), Some(ceiling)] {
                let (_root, effective) = resolved(engine, discrete, startup, false, true);
                let request = effective.engine_config.memory().request_bytes;
                match startup {
                    Some(95_563_022_336) => assert!(request < ceiling),
                    Some(peak) if peak == 112 << 30 => assert!(request > ceiling),
                    None => assert!(request >= ceiling),
                    _ => assert_eq!(request, ceiling),
                }
                let mut case = if engine == "sglang" {
                    sglang_case(&effective, startup).await
                } else {
                    vllm_case(&effective)
                };
                case["name"] = json!(format!("{engine}-discrete-{discrete}-startup-{startup:?}"));
                cases.push(case);
            }
        }
    }
    // A25 must not accidentally introduce byte-derived KV/state caps for the
    // looped model when adding declared-peak evidence to its native recipe.
    for startup in [None, Some(95_563_022_336), Some(224 << 30)] {
        let (_root, effective) = resolved("sglang", false, startup, true, true);
        let mut case = sglang_case(&effective, startup).await;
        let public: Value = serde_json::from_str(case["argv"][4].as_str().unwrap()).unwrap();
        let settings = &public["settings"];
        assert!(settings["max_total_tokens"].is_null());
        assert!(settings.get("max_mamba_cache_size").is_none());
        assert_eq!(settings["context_length"], json!(262_144));
        assert_eq!(settings["max_running_requests"], json!(48));
        case["name"] = json!(format!("inkling-startup-{startup:?}"));
        cases.push(case);
    }
    // Non-share launches retain exactly their closed memory descriptor shape.
    for discrete in [false, true] {
        let (_root, effective) = resolved("sglang", discrete, None, false, false);
        let mut case = sglang_case(&effective, None).await;
        case["name"] = json!(format!("ordinary-sglang-discrete-{discrete}"));
        cases.push(case);
    }
    python_contract(&cases);
}
