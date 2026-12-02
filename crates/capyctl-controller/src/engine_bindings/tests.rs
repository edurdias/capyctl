use super::*;
use capyctl_adapters::vllm::args::render_command;
use capyctl_adapters::ParkPolicy;
use capyctl_config::effective::{
    resolve_effective, resolve_effective_with_checkpoint, CheckpointFacts,
};
use capyctl_domain::resources::MemoryObservation;
use capyctl_store::Store;
use serde_json::{json, Value};

/// Builds a real `InitializeWork` for a vLLM deployment by driving the actual
/// store lifecycle: `ProfileBindings::spec` reads the binding's own frozen
/// profile (Spec §3), so a fixture assembled any other way would not exercise
/// the path production actually takes. `deep_park` is `"enabled"` or
/// `"disabled"` written into the host's runtime profile before admission, or
/// `None` for a host file that does not mention the switch at all.
fn vllm_work(deep_park: Option<&str>) -> InitializeWork {
    // SPEC §3: a parking residency on a profile that opts out of deep park is
    // refused at admission (`core.rs`'s `UnsupportedCombination`), so the
    // opted-out fixture asks for the residency deep park does not gate.
    let residency = if deep_park == Some("disabled") {
        "restart_only"
    } else {
        "deep"
    };
    vllm_work_with(deep_park, residency)
}

/// [`vllm_work`] with the deployment's declared residency stated explicitly.
fn vllm_work_with(deep_park: Option<&str>, residency: &str) -> InitializeWork {
    let source: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .expect("fixture JSON parses");
    let mut host = source["input"]["host"].clone();
    match deep_park {
        Some(value) => {
            host["runtime_profiles"]["local"]["security"]["deep_park"] = json!(value);
        }
        None => {
            host["runtime_profiles"]["local"]["security"]
                .as_object_mut()
                .expect("the fixture profile carries a security section")
                .remove("deep_park");
        }
    }
    let mut deployment = source["input"]["deployment"].clone();
    deployment["residency"] = json!(residency);

    admit(&deployment, &host)
}

/// Builds a real `InitializeWork` for an SGLang deployment the same way: the
/// golden effective fixture drives the actual store lifecycle, so `spec` reads
/// exactly what production reads.
fn sglang_work() -> InitializeWork {
    sglang_work_edit(|_| {})
}

/// Same fixture builder with a deployment mutation hook, so a test can shape
/// the frozen effective configuration before admission.
fn sglang_work_edit(edit: impl FnOnce(&mut Value)) -> InitializeWork {
    let source: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-sglang-golden.json"
    ))
    .expect("fixture JSON parses");
    let host = source["input"]["host"].clone();
    let mut deployment = source["input"]["deployment"].clone();
    edit(&mut deployment);

    admit(&deployment, &host)
}

/// Admits `deployment` against `host` through the real store lifecycle and
/// returns the Initialize work its accepted start plans. The host policy is
/// resolved with the provisional facts the store accepts a revision with
/// (ADR 0014 §7), as a llama.cpp revision resolves with nothing less.
fn admit(deployment: &Value, host: &Value) -> InitializeWork {
    admit_measured(deployment, host, None)
}

/// [`admit`], recording `measured` GGUF facts for the revision first, as the
/// host that measured a llama.cpp checkpoint reports them (ADR 0029 §9).
fn admit_measured(
    deployment: &Value,
    host: &Value,
    measured: Option<capyctl_domain::gguf::GgufFacts>,
) -> InitializeWork {
    admit_with_current_reserve(deployment, host, measured, None)
}

fn admit_with_current_reserve(
    deployment: &Value,
    host: &Value,
    measured: Option<capyctl_domain::gguf::GgufFacts>,
    current_reserve: Option<i64>,
) -> InitializeWork {
    let store = Store::open_in_memory().expect("open in-memory store");
    let session = store
        .begin_coordinator_session()
        .expect("begin coordinator session");
    let policy =
        resolve_effective_with_checkpoint(deployment, host, CheckpointFacts::provisional())
            .expect("fixture resolves")
            .host;
    let observations: Vec<_> = policy
        .domains
        .keys()
        .map(|domain| MemoryObservation {
            domain: domain.clone(),
            capacity_bytes: 1_i64 << 50,
            available_bytes: 1_i64 << 50,
            sampled_at_ms: 1000,
            outside_processes: None,
        })
        .collect();
    store
        .import_resource_policy(&session, &policy, &observations, 1000)
        .expect("import resource policy");

    let receipt = store
        .create_stopped_managed_configuration(
            &session,
            "owner",
            "toy",
            &json!({ "config": deployment }).to_string(),
            host,
            1700,
        )
        .expect("create managed configuration");
    if let Some(gguf) = measured {
        store
            .record_checkpoint_measurement(
                &session,
                &receipt.deployment_id,
                receipt.revision,
                "lab",
                &format!("sha256:{}", "1".repeat(64)),
                gguf.weights_bytes,
                None,
                None,
                capyctl_config::effective::DigestProvenance::Measured,
                None,
                Some(gguf),
                None,
                None,
                1750,
            )
            .expect("record the checkpoint measurement");
    }
    if let Some(reserve) = current_reserve {
        let mut current = policy.clone();
        current.domains.get_mut("unified").unwrap().free_reserve = reserve;
        store
            .import_resource_policy(&session, &current, &observations, 1770)
            .expect("update memory controls after freezing the deployment");
    }
    let fence = capyctl_store::lifecycle::DeploymentFence {
        deployment_id: receipt.deployment_id,
        revision: receipt.revision,
        generation: receipt.generation,
    };
    store
        .accept_start(&session, &fence, 1800, 10_000)
        .expect("accept start");
    store
        .next_initialize(&session)
        .expect("next initialize")
        .expect("a freshly accepted start plans initialize work")
}

/// A TensorFold deployment on the vLLM golden fixture, shaped as the config
/// crate's TensorFold fixture shapes it.
fn tensorfold_work() -> InitializeWork {
    let source: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .expect("fixture JSON parses");
    let mut host = source["input"]["host"].clone();
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = json!("tensorfold");
    profile["executable"] = json!("/opt/tf/bin/tensorfold");
    profile["build_fingerprint"] = json!("0.6.0");
    profile["args"] = json!([]);
    profile["security"]["deep_park"] = json!("disabled");
    profile["security"]["approved_paths"] = json!(["/srv/drafters"]);
    let mut deployment = source["input"]["deployment"].clone();
    deployment["residency"] = json!("restart_only");
    deployment["engine_config"] = json!({"context_length": 8192});
    admit(&deployment, &host)
}

fn bindings() -> ProfileBindings {
    ProfileBindings::new(
        PathBuf::from("/tmp/capyctl-test-logs"),
        PathBuf::from("/tmp/capyctl-test-runtime"),
    )
    .with_memory_reader(memory(128 << 30, 128 << 30))
    .with_placement_inventory(Some(publication("b")))
}

fn publication(digest: &str) -> capyctl_config::effective::HostPolicy {
    let mut host = sglang_work().effective().host.clone();
    host.device_inventory_digest = Some(digest.repeat(64));
    host
}

fn memory(physical: i64, ceiling: i64) -> capyctl_adapters::host_memory::MemoryReader {
    std::sync::Arc::new(move || {
        let mut sample = capyctl_adapters::host_memory::parse_meminfo(
            &format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                physical / 1024,
                physical / 1024
            ),
            1000,
        )
        .unwrap();
        sample.memory.capacity_bytes = ceiling;
        sample.memory.available_bytes = ceiling;
        Ok(sample)
    })
}
// T21, T26, #330 (ADR 0025): standalone starts use today's free reserve,
// although the deployment still carries yesterday's frozen host policy.
// The final environment assertion would fail if a launch dropped the reserve
// and fell back to one job.
#[test]
fn every_embedded_build_uses_the_current_reserve_not_the_snapshot() {
    use std::os::unix::fs::PermissionsExt;
    const RESERVE: i64 = 40 << 30;
    for engine in ["sglang", "vllm", "tensorfold"] {
        let fixture = if engine == "sglang" {
            include_str!("../../../capyctl-config/tests/fixtures/effective-sglang-golden.json")
        } else {
            include_str!("../../../capyctl-config/tests/fixtures/effective-vllm-golden.json")
        };
        let source: Value = serde_json::from_str(fixture).unwrap();
        let mut host = source["input"]["host"].clone();
        let mut deployment = source["input"]["deployment"].clone();
        if engine == "tensorfold" {
            host["runtime_profiles"]["local"]["engine"] = json!("tensorfold");
            host["runtime_profiles"]["local"]["executable"] = json!("/opt/tf/bin/tensorfold");
            host["runtime_profiles"]["local"]["build_fingerprint"] = json!("0.6.0");
            host["runtime_profiles"]["local"]["args"] = json!([]);
            host["runtime_profiles"]["local"]["security"]["deep_park"] = json!("disabled");
            deployment["residency"] = json!("restart_only");
            deployment["engine_config"] = json!({"context_length": 8192});
        }
        let work = admit_with_current_reserve(&deployment, &host, None, Some(RESERVE));
        assert_ne!(
            work.effective().host.domains["unified"].free_reserve,
            RESERVE
        );
        assert_eq!(
            work.policy().controls.domains["unified"].free_reserve,
            RESERVE
        );
        let dir = tempfile::tempdir().unwrap();
        let engines = dir.path().join("engines");
        std::fs::create_dir(&engines).unwrap();
        std::fs::set_permissions(&engines, std::fs::Permissions::from_mode(0o700)).unwrap();
        let bindings = bindings().with_engine_cache_root(engines);
        let (ready, reserve) = match bindings.spec(&work).unwrap() {
            AdapterSpec::Sglang { frozen, .. } => {
                (frozen.build_ready_bytes(), frozen.build_reserve_bytes())
            }
            AdapterSpec::Vllm {
                launch: Some(plan), ..
            } => (plan.build_ready_bytes, plan.build_reserve_bytes),
            AdapterSpec::Tensorfold {
                launch: Some(plan), ..
            } => (plan.build_ready_bytes, plan.build_reserve_bytes),
            _ => panic!("expected a compiling engine"),
        };
        assert_eq!(reserve, Some(RESERVE as u64), "{engine}");
        let (env, _) = capyctl_adapters::engine_env::toolchain_environment(
            None,
            &Default::default(),
            Some(200 << 30),
            ready,
            reserve,
            32,
        );
        let expected = (200 * (1_u64 << 30) - ready - RESERVE as u64)
            / capyctl_adapters::engine_env::BUILD_JOB_BYTES;
        assert!(expected > 1);
        assert_eq!(env["MAX_JOBS"], expected.to_string(), "{engine}");
    }
}

/// Spec §3: a host that disables deep park launches without sleep mode and
/// with vLLM's own development mode off, whatever the profile asked for.
// T21
#[test]
fn a_disabled_profile_launches_without_sleep_flags() {
    let work = vllm_work(Some("disabled"));
    let spec = bindings().spec(&work).expect("vllm spec builds");
    let AdapterSpec::Vllm { policy, launch, .. } = spec else {
        panic!("fixture profile declares vllm");
    };
    assert_eq!(policy, ParkPolicy::Disabled);
    let launch = launch.expect("an owned vllm binding carries a launch plan");
    assert!(
        launch.sleep_flags.is_empty(),
        "deep_park disabled must render no sleep flags: {:?}",
        launch.sleep_flags
    );
    let rendered = render_command(&launch).expect("plan renders");
    assert_eq!(
        rendered.env.get("VLLM_SERVER_DEV_MODE").map(String::as_str),
        Some("0")
    );
}

/// SPEC §9.1: an explicitly enabled profile launches ready to park, in vLLM's development
/// mode, with the sleep/eager-load flags that mode needs.
// T21
#[test]
fn an_enabled_profile_launches_with_sleep_mode() {
    let work = vllm_work(Some("enabled"));
    let spec = bindings().spec(&work).expect("vllm spec builds");
    let AdapterSpec::Vllm { policy, launch, .. } = spec else {
        panic!("fixture profile declares vllm");
    };
    assert_eq!(policy, ParkPolicy::Enabled);
    let launch = launch.expect("an owned vllm binding carries a launch plan");
    assert!(
        !launch.sleep_flags.is_empty(),
        "deep_park enabled with sleep mode requested must render sleep flags"
    );
    let rendered = render_command(&launch).expect("plan renders");
    assert_eq!(
        rendered.env.get("VLLM_SERVER_DEV_MODE").map(String::as_str),
        Some("1")
    );
}

/// SPEC §9.1 / ADR 0012: omitted host policy enables deep parking, and the
/// mandatory controls come with it: the guard middleware is loaded and the
/// engine key never reaches argv.
// T21
#[test]
fn a_profile_that_does_not_mention_deep_park_launches_with_it_enabled() {
    let work = vllm_work(None);
    let spec = bindings().spec(&work).expect("vllm spec builds");
    let AdapterSpec::Vllm { policy, launch, .. } = spec else {
        panic!("the fixture profile declares vllm");
    };
    assert_eq!(policy, ParkPolicy::Enabled);
    let launch = launch.expect("an owned vllm binding carries a launch plan");
    assert!(!launch.sleep_flags.is_empty());
    let rendered = render_command(&launch).expect("plan renders");
    assert_eq!(
        rendered.env.get("VLLM_SERVER_DEV_MODE").map(String::as_str),
        Some("1")
    );
    assert!(rendered
        .argv
        .windows(2)
        .any(|pair| pair == ["--middleware", "capyctl_vllm_guard.RequireEngineKey"]));
    assert!(!rendered.argv.iter().any(|argument| argument == "--api-key"));
}

/// SPEC §6.2: `restart_only` prohibits sleep calls. Default-on deep parking
/// (ADR 0012) does not give a restart-only deployment a park-capable adapter.
// T21
#[test]
fn a_restart_only_deployment_never_gets_a_park_policy() {
    for deep_park in [None, Some("enabled"), Some("disabled")] {
        let work = vllm_work_with(deep_park, "restart_only");
        let spec = bindings().spec(&work).expect("vllm spec builds");
        let AdapterSpec::Vllm { policy, .. } = spec else {
            panic!("the fixture profile declares vllm");
        };
        assert_eq!(policy, ParkPolicy::Disabled, "{deep_park:?}");
    }
}

/// SPEC §9.1 / T21, ADR 0012: an embedded vLLM launch keys its control routes
/// apart from inference, exactly as a remote host's does. The spec carries a
/// fresh admin credential beside the inference key, the two differ, and each
/// build issues new ones (SPEC §13.3: one key per launch).
// T21 T37
#[test]
fn a_vllm_spec_carries_a_fresh_admin_key_apart_from_the_inference_key() {
    let work = vllm_work(None);
    let keys = || {
        let AdapterSpec::Vllm {
            engine_key,
            admin_key,
            ..
        } = bindings().spec(&work).expect("vllm spec builds")
        else {
            panic!("the fixture profile declares vllm");
        };
        (
            engine_key.expect("an owned launch carries an inference key"),
            admin_key.expect("an owned launch carries an admin key"),
        )
    };
    let (inference, admin) = keys();
    assert_ne!(inference, admin, "the two roles must carry distinct keys");
    for key in [&inference, &admin] {
        assert_eq!(hex::decode(key).expect("hex").len(), 32);
    }
    let (next_inference, next_admin) = keys();
    assert_ne!(inference, next_inference);
    assert_ne!(
        admin, next_admin,
        "an admin key is never reused across launches"
    );
}

/// The SGLang branch builds the real frozen native launch and names both
/// credential references it will seal: the launch, its two keys, its wrapper
/// and its log are all resolved here, so a resolved adapter that cannot launch
/// is a construction failure, not a discovery at spawn time.
// T16
#[test]
fn an_sglang_spec_builds_the_native_launch_with_both_credential_references() {
    let work = sglang_work();
    let binding = work.binding_id().to_owned();
    let incarnation = work.incarnation().to_owned();
    let deployment = work.fence().deployment_id.clone();
    let endpoint = work.endpoint().to_owned();
    let spec = bindings().spec(&work).expect("the sglang spec builds");
    let AdapterSpec::Sglang {
        frozen,
        inference,
        admin,
        observer,
        wrapper,
        log,
        session,
        ..
    } = spec
    else {
        panic!("the fixture profile declares sglang");
    };
    assert!(observer.is_none(), "a launch adapter has no observer");
    assert!(
        session.is_none(),
        "the coordinator, not the bindings, threads the session ULID"
    );
    assert_eq!(
        frozen.inference_credential_ref(),
        format!("sglang-inference-{binding}")
    );
    assert_eq!(
        frozen.admin_credential_ref(),
        format!("sglang-admin-{binding}")
    );
    assert_eq!(frozen.metadata().binding_id, binding);
    assert_eq!(frozen.metadata().incarnation, incarnation);
    assert_eq!(frozen.metadata().endpoint, format!("http://{endpoint}"));
    // The served name is the deployment's own route name, the same rule the
    // vLLM branch follows — here the golden fixture's first route.
    assert_eq!(frozen.metadata().served_name, "toy");
    // The two keys are fresh, distinct, and hex so the factory can decode and
    // seal both roles.
    for key in [&inference, &admin] {
        assert_eq!(key.len(), 64, "{key}");
        assert!(key.bytes().all(|byte| byte.is_ascii_hexdigit()), "{key}");
    }
    assert_ne!(inference, admin, "the two roles carry distinct keys");
    assert_eq!(
        wrapper,
        Some(PathBuf::from("/tmp/capyctl-test-runtime").join("sglang_entry.py"))
    );
    assert_eq!(
        log.as_deref(),
        Some(format!("/tmp/capyctl-test-logs/{deployment}/{incarnation}.log").as_str())
    );
}

// T22 T33: missing publication must not restore the historical digest. The
// runtime's unasserted-placement regression pins the native no-engine refusal.
#[test]
fn new_and_retained_sglang_specs_use_only_the_boot_publication() {
    let source: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-sglang-golden.json"
    ))
    .unwrap();
    let mut host = source["input"]["host"].clone();
    host["device_inventory_digest"] = json!("a".repeat(64));
    let work = admit(&source["input"]["deployment"], &host);
    for published in [None, Some(publication("b"))] {
        let binding = bindings().with_placement_inventory(published.clone());
        for spec in [binding.spec(&work), binding.spec_retained(&work)] {
            let AdapterSpec::Sglang { frozen, .. } = spec.unwrap() else {
                panic!("the fixture profile declares SGLang");
            };
            assert_eq!(
                frozen.metadata().placement_digest,
                published
                    .as_ref()
                    .and_then(|host| host.device_inventory_digest.clone())
            );
        }
        assert_eq!(
            work.effective().host.device_inventory_digest,
            Some("a".repeat(64)),
            "the accepted snapshot stays historical"
        );
    }
}

// T22 T33 / ADR 0019, ADR 0035: replaced or removed cards cannot inherit
// the selected physical pin's accounting domain.
#[test]
fn published_selected_gpu_identity_must_match_the_accepted_pin() {
    let source: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-sglang-golden.json"
    ))
    .unwrap();
    let mut host = source["input"]["host"].clone();
    host["resource_policy"]["devices"]["gpu0"]["physical_gpu_uuid"] =
        json!("GPU-09631200-fdff-a345-295f-a1a6f84b2f84");
    let work = admit(&source["input"]["deployment"], &host);
    let mut published = work.effective().host.clone();
    published.device_inventory_digest = Some("b".repeat(64));
    let binding = bindings().with_placement_inventory(Some(published.clone()));
    let AdapterSpec::Sglang { frozen, .. } = binding.spec(&work).unwrap() else {
        panic!("SGLang fixture");
    };
    assert_eq!(
        frozen.metadata().placement_digest,
        published.device_inventory_digest
    );
    for uuid in [
        None,
        Some("GPU-19631200-fdff-a345-295f-a1a6f84b2f84".into()),
    ] {
        published.devices.get_mut("gpu0").unwrap().physical_gpu_uuid = uuid;
        let binding = bindings().with_placement_inventory(Some(published.clone()));
        assert!(matches!(
            binding.spec(&work),
            Err(CoordinatorError::PlacementInventoryChanged)
        ));
    }
    published.devices.remove("gpu0");
    assert!(matches!(
        bindings()
            .with_placement_inventory(Some(published))
            .spec(&work),
        Err(CoordinatorError::PlacementInventoryChanged)
    ));
}

// T22: an accepted snapshot that recorded no UUID for the selected device,
// against a publication that names one, is refused as changed.
#[test]
fn a_snapshot_without_a_uuid_is_refused_against_a_published_uuid() {
    let source: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-sglang-golden.json"
    ))
    .unwrap();
    let host = source["input"]["host"].clone();
    let work = admit(&source["input"]["deployment"], &host);
    assert_eq!(
        work.effective().host.devices["gpu0"].physical_gpu_uuid,
        None,
        "the fixture snapshot records no UUID"
    );
    let mut published = work.effective().host.clone();
    published.device_inventory_digest = Some("b".repeat(64));
    published.devices.get_mut("gpu0").unwrap().physical_gpu_uuid =
        Some("GPU-19631200-fdff-a345-295f-a1a6f84b2f84".into());
    let result = bindings()
        .with_placement_inventory(Some(published))
        .spec(&work);
    let error = result.err().expect("the snapshot recorded no identity");
    assert!(matches!(error, CoordinatorError::PlacementInventoryChanged));
    assert!(error
        .to_string()
        .starts_with("placement_inventory_changed:"));
}

/// SPEC §§6.2, 9.2: restart-only is a first-class tier for every backend. An
/// SGLang `restart_only` deployment builds its native launch, and the rendered
/// public settings carry no memory saver and no weight backup, so the engine it
/// starts has no park surface.
// T21 T22
#[test]
fn a_restart_only_sglang_deployment_launches_without_the_memory_saver() {
    let work = sglang_work_edit(|deployment| {
        deployment["residency"] = json!("restart_only");
    });
    assert_eq!(
        work.effective().residency,
        capyctl_config::effective::Residency::RestartOnly
    );
    let spec = bindings()
        .spec(&work)
        .expect("a restart_only SGLang spec builds");
    let AdapterSpec::Sglang { frozen, .. } = spec else {
        panic!("the fixture profile declares sglang");
    };
    capyctl_adapters::sglang::SglangAdapter::from_frozen(&frozen, None)
        .expect("the frozen restart_only shape is accepted");
    let rendered = capyctl_adapters::sglang::SglangLaunch::from_frozen(&frozen)
        .expect("the restart_only launch renders");
    let settings = &rendered.public_metadata()["settings"];
    assert_eq!(settings["memory_saver"], json!(false));
    assert_eq!(settings["cpu_weight_backup"], json!(false));
    assert_eq!(settings["weight_restore"], json!("disk_reload"));
}

/// The pinned native builder is SGLang's own: a work that names another family
/// is refused rather than adapted, and the family match in `resolve` is what
/// keeps a spec from being driven through the wrong adapter.
#[test]
fn the_native_builder_refuses_another_family() {
    let work = vllm_work(None);
    assert!(
        crate::native_launch::frozen_for_launch(
            &work,
            work.effective(),
            "toy".into(),
            "i-ref".into(),
            "a-ref".into()
        )
        .is_err(),
        "a vLLM profile must not build an SGLang launch"
    );
}

/// Spec §3: the served name is the deployment's first frozen route, not a
/// derived binding artifact and not the deployment name. The ordinary writer
/// freezes routes in its own stored order; `routes.first()` on the frozen
/// effective is the rule, exactly as the vLLM branch reads it.
// T16
#[test]
fn an_sglang_served_name_is_the_frozen_effective_first_route() {
    let work = sglang_work_edit(|deployment| {
        deployment["routes"] = json!(["gamma", "alpha"]);
    });
    let first = work.effective().routes.first().cloned().unwrap();
    let spec = bindings().spec(&work).expect("the sglang spec builds");
    let AdapterSpec::Sglang { frozen, .. } = spec else {
        panic!("the fixture profile declares sglang");
    };
    assert_ne!(first, "toy", "the route must not fall back to the name");
    assert_eq!(frozen.metadata().served_name, first);
}

/// SPEC §9.2 (W5): with the host's saver observation directory, a memory-saver
/// SGLang launch is built with the launch-wide observer that parks and restores
/// it on saver evidence and hands the launch that directory to enroll in; a
/// `restart_only` launch gets none. A restarted standalone builds the same
/// observer over the same directory, so a parked launch it adopts is observed
/// through the enrollment the engine made before the restart.
// T22 T33
#[test]
fn a_memory_saver_sglang_spec_carries_the_saver_observer() {
    let dir = PathBuf::from("/tmp/capyctl-test-state/observation");
    let observed = || bindings().with_saver_observation(dir.clone());
    for _restart in 0..2 {
        let spec = observed()
            .spec(&sglang_work())
            .expect("the sglang spec builds");
        let AdapterSpec::Sglang {
            frozen, observer, ..
        } = spec
        else {
            panic!("the fixture profile declares sglang");
        };
        assert!(frozen.settings().memory_saver);
        let observer = observer.expect("a memory-saver launch is observed");
        assert_eq!(observer.observation_dir(), Some(dir.clone()));
    }
    let restart_only = sglang_work_edit(|deployment| {
        deployment["residency"] = json!("restart_only");
    });
    let AdapterSpec::Sglang { observer, .. } = observed().spec(&restart_only).unwrap() else {
        panic!("the fixture profile declares sglang");
    };
    assert!(observer.is_none(), "a restart_only launch never parks");
}

/// SPEC §8.2 / T21 (owner decision 2026-09-25): a standalone SGLang launch
/// keeps its file rendezvous in `<root>/<incarnation>` inside the private
/// root, as on a host, and the entry's `/tmp` fallback is never selected; the
/// directory goes once the launch is proved gone.
// T21 T37
#[test]
fn a_standalone_sglang_launch_keeps_its_rendezvous_in_the_private_root() {
    use std::os::unix::fs::DirBuilderExt;
    let work = sglang_work();
    // Without a root the entry falls back to its own directory.
    let AdapterSpec::Sglang { rendezvous, .. } = bindings().spec(&work).unwrap() else {
        panic!("the fixture profile declares sglang");
    };
    assert_eq!(rendezvous, None);

    let state = tempfile::tempdir().unwrap();
    let root = state.path().join("rendezvous");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let bindings = bindings().with_rendezvous_root(root.clone());
    let AdapterSpec::Sglang { rendezvous, .. } = bindings.spec(&work).unwrap() else {
        panic!("the fixture profile declares sglang");
    };
    let dir = rendezvous.expect("a private root names the launch's directory");
    assert_eq!(dir, root.join(work.incarnation()));
    assert!(!dir.starts_with(std::env::temp_dir().join("capyctl-rdzv")));

    // The entry creates it and leaves its store; stop evidence removes both.
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    std::fs::write(dir.join("store"), b"rendezvous").unwrap();
    bindings.launch_gone(work.incarnation());
    assert!(!dir.exists());
    assert!(root.is_dir(), "the root itself stays");
}

/// A golden deployment on a discrete host: one 16 GB card (`gpu0`, a device
/// domain) beside host RAM, the phases derived from a 12 GiB device request.
fn discrete_work(golden: &str) -> InitializeWork {
    let store = Store::open_in_memory().expect("open in-memory store");
    let session = store
        .begin_coordinator_session()
        .expect("begin coordinator session");
    let source: Value = serde_json::from_str(golden).expect("fixture JSON parses");
    let mut host = source["input"]["host"].clone();
    host["resource_policy"]["domains"] = json!({
        "system": {"memory": "distinct", "managed_limit": "30GiB", "free_reserve": "12GiB",
                   "parked_limit": "15GiB"},
        "gpu0": {"memory": "device", "device": "gpu0", "managed_limit": "14848MiB",
                 "free_reserve": "1536MiB", "parked_limit": "2GiB"}
    });
    host["resource_policy"]["devices"] = json!({"gpu0": {"domain": "gpu0", "sharing": "shared"}});
    let mut deployment = source["input"]["deployment"].clone();
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["residency"] = json!("restart_only");
    deployment["engine_config"]["memory"] =
        json!({"request": "12GiB", "kv_cache": "4GiB", "startup": "12GiB"});
    let policy = resolve_effective(&deployment, &host)
        .expect("fixture resolves")
        .host;
    let observations: Vec<_> = policy
        .domains
        .keys()
        .map(|domain| MemoryObservation {
            domain: domain.clone(),
            capacity_bytes: 1_i64 << 50,
            available_bytes: 1_i64 << 50,
            sampled_at_ms: 1000,
            outside_processes: None,
        })
        .collect();
    store
        .import_resource_policy(&session, &policy, &observations, 1000)
        .expect("import resource policy");
    let receipt = store
        .create_stopped_managed_configuration(
            &session,
            "owner",
            "toy",
            &json!({ "config": deployment }).to_string(),
            &host,
            1700,
        )
        .expect("create managed configuration");
    let fence = capyctl_store::lifecycle::DeploymentFence {
        deployment_id: receipt.deployment_id,
        revision: receipt.revision,
        generation: receipt.generation,
    };
    store
        .accept_start(&session, &fence, 1800, 10_000)
        .expect("accept start");
    store
        .next_initialize(&session)
        .expect("next initialize")
        .expect("a freshly accepted start plans initialize work")
}

/// Discrete GPU design §6 (ADR 0019): an embedded launch on a device domain is
/// sized against the total of the card the boot sample observed: vLLM's
/// utilization is the device request's share of it, and SGLang's settings
/// carry it for `mem_fraction_static`. Without the card's total the launch is
/// refused, never sized against host memory.
// T26
#[test]
fn an_embedded_discrete_launch_is_sized_against_the_card() {
    let card = std::collections::BTreeMap::from([(0_u32, 16376_i64 << 20)]);
    let vllm = discrete_work(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ));
    assert!(bindings().spec(&vllm).is_err(), "no card total, no launch");
    let spec = bindings()
        .with_device_totals(card.clone())
        .spec(&vllm)
        .expect("vllm spec builds");
    let AdapterSpec::Vllm { launch, .. } = spec else {
        panic!("fixture profile declares vllm");
    };
    let launch = launch.expect("an owned vllm binding carries a launch plan");
    assert_eq!(launch.granted.gpu_utilization_units, Some(7_503_663_899));
    let sglang = discrete_work(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-sglang-golden.json"
    ));
    assert!(
        bindings().spec(&sglang).is_err(),
        "no card total, no launch"
    );
    let spec = bindings()
        .with_device_totals(card)
        .spec(&sglang)
        .expect("sglang spec builds");
    let AdapterSpec::Sglang { frozen, .. } = spec else {
        panic!("fixture profile declares sglang");
    };
    assert_eq!(
        frozen.settings().memory.device_total_bytes,
        Some(16376 << 20)
    );
}

fn unified_share_work(engine: &str) -> (InitializeWork, i64) {
    let source: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/f2-deployment.json"
    ))
    .unwrap();
    let (mut deployment, mut host) = (source["deployment"].clone(), source["host"].clone());
    deployment.as_object_mut().unwrap().remove("resources");
    deployment["engine_config"] = json!({"context_length": 4096, "memory": {"share": 0.5}});
    host["runtime_profiles"]["local"]["engine"] = engine.into();
    host["runtime_profiles"]["local"]["args"] = json!([]);
    host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] = "secret://admin".into();
    let total = 128 << 30;
    host["resource_policy"]["domains"] = json!({
        "unified": {"memory": "unified",
            "managed_limit": format!("{}B", total - total / 8),
            "free_reserve": format!("{}B", total / 16)}
    });
    let policy = capyctl_config::effective::normalize_host_policy(&host).unwrap();
    let observations = vec![MemoryObservation {
        domain: "unified".into(),
        capacity_bytes: total,
        available_bytes: total,
        sampled_at_ms: 1000,
        outside_processes: None,
    }];
    let store = Store::open_in_memory().unwrap();
    let session = store.begin_coordinator_session().unwrap();
    store
        .import_resource_policy(&session, &policy, &observations, 1000)
        .unwrap();
    let target = capyctl_store::managed_configuration::HostTarget {
        host_id: "lab".into(),
        host_name: "lab".into(),
        trusted_host: host,
        scoped: false,
        observations,
    };
    let receipt = store
        .create_managed_configuration_on_hosts(
            &session,
            "owner",
            "share",
            &json!({"config": deployment}).to_string(),
            &[target],
            &[],
            1000,
        )
        .unwrap();
    store
        .accept_start(
            &session,
            &capyctl_store::lifecycle::DeploymentFence {
                deployment_id: receipt.deployment_id,
                revision: receipt.revision,
                generation: receipt.generation,
            },
            1100,
            10_000,
        )
        .unwrap();
    (store.next_initialize(&session).unwrap().unwrap(), total)
}

// T52: embedded unified launches keep the frozen observation without asking
// an integrated GPU for a nonexistent per-card memory counter.
#[test]
fn fixed_share_unified_bindings_build_both_engines_without_device_totals() {
    for engine in ["vllm", "sglang"] {
        let (work, total) = unified_share_work(engine);
        let bindings = bindings();
        let sized = bindings.sized(&work).unwrap();
        assert_eq!(
            sized.engine_config.memory().share.unwrap().total_bytes,
            total
        );
        assert!(bindings.spec(&work).is_ok(), "{engine}");
    }
}

// T52: only the current physical total above the current domain ceiling proves
// a tighter cgroup; a changed physical denominator in either direction is drift.
#[test]
fn fixed_share_unified_binding_distinguishes_changed_total_from_tighter_cgroup() {
    for (before, now) in [
        (130_663_170_048, 130_662_936_576),
        (130_662_936_576, 130_663_170_048),
    ] {
        let error = check_engine_share_total(before, now, now).unwrap_err();
        assert!(error
            .to_string()
            .contains("fixed_share_memory_total_changed"));
        assert!(error.to_string().contains("deploy it again"));
        assert!(check_engine_share_total(now, now, now).is_ok());
    }
    let error = check_engine_share_total(121 << 30, 128 << 30, 121 << 30).unwrap_err();
    assert!(error
        .to_string()
        .contains("fixed_share_total_exceeds_ceiling"));
    for engine in ["vllm", "sglang"] {
        let (work, total) = unified_share_work(engine);
        for (physical, ceiling, code) in [
            (total, total / 2, "fixed_share_total_exceeds_ceiling"),
            (total / 2, total / 2, "fixed_share_memory_total_changed"),
            (total * 2, total * 2, "fixed_share_memory_total_changed"),
        ] {
            let error = bindings()
                .with_memory_reader(memory(physical, ceiling))
                .sized(&work)
                .unwrap_err();
            assert!(error.to_string().contains(code), "{engine}: {error}");
        }
    }
}

// T41 (ADR 0023 §3): the embedded path builds the same TensorFold plan the
// host agent builds, with the private extensions directory, and no key.
#[test]
fn a_tensorfold_profile_builds_a_tensorfold_spec() {
    use std::os::unix::fs::PermissionsExt;
    let work = tensorfold_work();
    let dir = tempfile::tempdir().unwrap();
    let engines = dir.path().join("engines");
    std::fs::create_dir(&engines).unwrap();
    std::fs::set_permissions(&engines, std::fs::Permissions::from_mode(0o700)).unwrap();
    let bindings = ProfileBindings::new(dir.path().join("logs"), dir.path().join("runtime"))
        .with_engine_cache_root(engines);
    let AdapterSpec::Tensorfold {
        launch: Some(launch),
        extensions_built,
        ..
    } = bindings.spec(&work).unwrap()
    else {
        panic!("a TensorFold spec");
    };
    assert!(!extensions_built);
    assert!(launch
        .extensions_dir
        .unwrap()
        .ends_with("tensorfold/0.6.0/torch_extensions"));
    let without = ProfileBindings::new(dir.path().join("logs"), dir.path().join("runtime"));
    assert!(
        without.spec(&work).is_err(),
        "no private cache root, no launch"
    );
}

/// A llama.cpp deployment on the lab fixture, its checkpoint `checkpoint`.
fn llamacpp_work(checkpoint: &std::path::Path) -> InitializeWork {
    let all: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/f2-deployment.json"
    ))
    .expect("fixture JSON parses");
    let (mut deployment, mut host) = (all["deployment"].clone(), all["host"].clone());
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = json!("llamacpp");
    profile["executable"] = json!("/opt/llama.cpp/bin/llama-server");
    profile["build_fingerprint"] = json!("0.6.0+d812350");
    profile["args"] = json!([]);
    profile["security"]["deep_park"] = json!("disabled");
    deployment["residency"] = json!("restart_only");
    deployment["model"]["path"] = json!(checkpoint);
    deployment["engine_config"] = json!({"context_length": 8000});
    // ADR 0029 §9: the facts the host reads beside the weights.
    let gguf = resolve_effective_with_checkpoint(
        &deployment,
        &host,
        CheckpointFacts {
            weights_bytes: Some(0),
            ..CheckpointFacts::default()
        },
    )
    .expect("fixture resolves")
    .gguf_facts()
    .expect("a llama.cpp deployment reads its GGUF facts");
    admit_measured(&deployment, &host, Some(gguf))
}

// T42 T16 (ADR 0029 §6, §10): the embedded path builds the plan the host
// agent builds, with the private configuration and cache directories and no
// key; every start of the revision (a wake is a fresh launch) renders the
// same pinned command. Without a private cache root nothing launches.
#[test]
fn a_llamacpp_profile_builds_a_llamacpp_spec() {
    use std::os::unix::fs::PermissionsExt;
    let checkpoint = tempfile::tempdir().unwrap();
    std::fs::write(checkpoint.path().join("toy-Q4_K_M.gguf"), "GGUF").unwrap();
    let work = llamacpp_work(checkpoint.path());
    let dir = tempfile::tempdir().unwrap();
    let engines = dir.path().join("engines");
    std::fs::create_dir(&engines).unwrap();
    std::fs::set_permissions(&engines, std::fs::Permissions::from_mode(0o700)).unwrap();
    let bindings = ProfileBindings::new(dir.path().join("logs"), dir.path().join("runtime"))
        .with_engine_cache_root(engines);
    let render = || {
        let AdapterSpec::Llamacpp {
            launch: Some(launch),
            model_id,
            fingerprint,
            ..
        } = bindings.spec(&work).unwrap()
        else {
            panic!("a llama.cpp spec");
        };
        assert_eq!(model_id, launch.served_model_name);
        assert_eq!(fingerprint, "0.6.0+d812350");
        assert!(launch.config_dir.ends_with("engines/llamacpp/config"));
        capyctl_adapters::llamacpp::render_command(&launch).unwrap()
    };
    let first = render();
    assert!(first.argv.windows(2).any(|w| w == ["--ctx-size", "32768"]));
    assert!(!first.env.keys().any(|name| name.contains("KEY")));
    let again = render();
    assert_eq!(
        (again.argv, again.env),
        (first.argv, first.env),
        "a fresh launch renders the pinned command"
    );
    let without = ProfileBindings::new(dir.path().join("logs"), dir.path().join("runtime"));
    assert!(
        without.spec(&work).is_err(),
        "no private cache root, no launch"
    );
}

/// This test process: certainly alive while the test runs.
fn own_identity() -> capyctl_domain::completion::ProcessIdentity {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let close = stat.rfind(')').unwrap();
    capyctl_domain::completion::ProcessIdentity {
        role: "api".into(),
        pid: std::process::id(),
        boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .unwrap()
            .trim()
            .to_owned(),
        start_ticks: stat[close + 2..]
            .split_whitespace()
            .nth(19)
            .unwrap()
            .parse()
            .unwrap(),
    }
}

// T41 (ADR 0023 §3, found live 2026-10-02): on the embedded path a build
// killed mid way left its lock. With no retained launch whose recorded
// process may still run, the next launch clears it and reads the build state
// again; a retained launch that may be building keeps it.
#[test]
fn an_embedded_launch_clears_a_killed_builds_lock_only_without_a_live_owner() {
    use std::os::unix::fs::PermissionsExt;
    let work = tensorfold_work();
    let dir = tempfile::tempdir().unwrap();
    let engines = dir.path().join("engines");
    std::fs::create_dir(&engines).unwrap();
    std::fs::set_permissions(&engines, std::fs::Permissions::from_mode(0o700)).unwrap();
    let bindings = ProfileBindings::new(dir.path().join("logs"), dir.path().join("runtime"))
        .with_engine_cache_root(engines);
    let mut spec = bindings.spec(&work).unwrap();
    let AdapterSpec::Tensorfold {
        launch: Some(launch),
        ..
    } = &spec
    else {
        panic!("a TensorFold spec");
    };
    let extension = PathBuf::from(launch.extensions_dir.clone().unwrap()).join("tensorfold_qmm_v5");
    std::fs::create_dir(&extension).unwrap();
    std::fs::write(extension.join("tensorfold_qmm_v5.so"), "ELF").unwrap();
    std::fs::write(extension.join("lock"), "").unwrap();
    clear_stale_build_locks(&mut spec, &[own_identity()]);
    assert!(
        extension.join("lock").exists(),
        "a live owner may be building"
    );
    clear_stale_build_locks(&mut spec, &[]);
    assert!(!extension.join("lock").exists());
    let AdapterSpec::Tensorfold {
        extensions_built, ..
    } = spec
    else {
        unreachable!()
    };
    assert!(
        extensions_built,
        "the build state is read after the lock goes"
    );
}

/// A custom engine deployment on the lab fixture: the profile carries
/// `manifest`, its checkpoint `checkpoint`.
fn custom_work(checkpoint: &std::path::Path, manifest: &str) -> InitializeWork {
    let all: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/f2-deployment.json"
    ))
    .expect("fixture JSON parses");
    let (mut deployment, mut host) = (all["deployment"].clone(), all["host"].clone());
    let custom = capyctl_config::custom::CustomProfile::new(
        capyctl_config::custom::CustomManifest::parse(manifest).unwrap(),
    );
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = json!("custom");
    profile["executable"] = json!("/opt/basal/bin/basal-serve");
    profile["build_fingerprint"] = json!(custom.manifest.build_fingerprint());
    profile["args"] = json!([]);
    profile["env"] = json!({});
    profile["security"]["deep_park"] = json!("disabled");
    profile["custom"] = serde_json::to_value(&custom).unwrap();
    deployment["residency"] = json!("restart_only");
    deployment["model"]["path"] = json!(checkpoint);
    deployment["engine_config"] = json!({"context_length": 4096});
    deployment["api"] = json!(custom.manifest.api);
    admit_measured(&deployment, &host, None)
}

// T44 (ADR 0031 §2, §7): the embedded path builds the custom spec through
// the shared builder: the manifest's API, health path and idle signal, the
// served route, and a fresh key only when the manifest uses `{api_key}`,
// which the resolver hands to the plan.
#[test]
fn a_custom_profile_builds_a_custom_spec() {
    let checkpoint = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let bindings = ProfileBindings::new(dir.path().join("logs"), dir.path().join("runtime"));
    let keyed = custom_work(
        checkpoint.path(),
        "kind: custom_engine\nschema_version: 1\napi: decisions\nversion: \"2.2.0\"\n\
         args: [--host, \"{host}\", --port, \"{port}\", --model, \"{model_dir}\", \"--key={api_key}\"]\n\
         health: /health\nidle: {url: /stats, json: [queue.running]}\n",
    );
    let AdapterSpec::Custom {
        launch: Some(launch),
        model_id,
        fingerprint,
        api,
        field_types,
        inputs,
        api_key: Some(key),
        idle: Some(idle),
        health,
        endpoint,
    } = bindings.spec(&keyed).unwrap()
    else {
        panic!("a keyed custom spec");
    };
    assert_eq!(model_id, launch.values.served_name);
    assert_eq!(fingerprint, "2.2.0");
    assert_eq!(api, capyctl_config::effective::DeploymentApi::Decisions);
    assert!(
        field_types.is_empty(),
        "only extraction manifests declare types"
    );
    assert!(
        inputs.is_empty(),
        "only extraction manifests declare inputs"
    );
    assert_eq!(health.as_deref(), Some("/health"));
    assert_eq!(idle.json, vec!["queue.running"]);
    assert_eq!(key.len(), 64, "a fresh 32-byte key, hex");
    assert_eq!(Some(launch.values.port), endpoint.port());
    assert_eq!(launch.values.context_length, Some(4096));
    assert_eq!(
        launch.values.api_key, None,
        "the resolver hands the plan its key"
    );
    assert_eq!(launch.values.model_dir, checkpoint.path().to_string_lossy());
    let unkeyed = custom_work(
        checkpoint.path(),
        "kind: custom_engine\nschema_version: 1\napi: chat\n\
         args: [--host, \"{host}\", --port, \"{port}\", --model, \"{model_dir}\"]\n",
    );
    let AdapterSpec::Custom { api_key, idle, .. } = bindings.spec(&unkeyed).unwrap() else {
        panic!("a custom spec");
    };
    assert_eq!(api_key, None, "no key for a manifest without {{api_key}}");
    assert_eq!(idle, None);
}

/// A TensorRT-LLM deployment on the lab fixture, shaped as the config
/// crate's TensorRT-LLM fixture shapes it, its checkpoint `checkpoint`.
fn tensorrt_llm_work(checkpoint: &std::path::Path) -> InitializeWork {
    let all: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/f2-deployment.json"
    ))
    .expect("fixture JSON parses");
    let (mut deployment, mut host) = (all["deployment"].clone(), all["host"].clone());
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = json!("tensorrt-llm");
    profile["executable"] = json!("/home/u/tensorrt-llm-1.2.1-venv/bin/trtllm-serve");
    profile["build_fingerprint"] = json!("1.2.1");
    profile["args"] = json!([]);
    profile["env"] = json!({});
    profile["security"]["deep_park"] = json!("disabled");
    deployment["residency"] = json!("restart_only");
    deployment["model"]["path"] = json!(checkpoint);
    deployment["engine_config"] = json!({"memory": {"kv_cache": "4GiB"}});
    admit_measured(&deployment, &host, None)
}

// T49 T16 (ADR 0038 §3, §9): the embedded path builds the plan the host
// agent builds, through the shared builder: no key, the served route, the
// grant's `max_tokens`, and the launch's own directory in the role's
// private per-launch root, removed once the launch is proved gone. Without
// a private root nothing launches.
#[test]
fn a_tensorrt_llm_profile_builds_a_tensorrt_llm_spec() {
    use std::os::unix::fs::DirBuilderExt;
    let checkpoint = tempfile::tempdir().unwrap();
    std::fs::write(
        checkpoint.path().join("config.json"),
        json!({
            "architectures": ["Qwen3ForCausalLM"], "model_type": "qwen3",
            "num_hidden_layers": 36, "num_attention_heads": 32, "num_key_value_heads": 8,
            "head_dim": 128, "hidden_size": 2560, "torch_dtype": "bfloat16",
            "max_position_embeddings": 40960, "use_sliding_window": false,
            "max_window_layers": 36, "vocab_size": 151936
        })
        .to_string(),
    )
    .unwrap();
    let work = tensorrt_llm_work(checkpoint.path());
    let state = tempfile::tempdir().unwrap();
    let without = ProfileBindings::new(state.path().join("logs"), state.path().join("runtime"));
    assert!(
        without.spec(&work).is_err(),
        "no private per-launch root, no launch"
    );
    let root = state.path().join("rendezvous");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let bindings = ProfileBindings::new(state.path().join("logs"), state.path().join("runtime"))
        .with_rendezvous_root(root.clone());
    let AdapterSpec::TensorrtLlm {
        endpoint,
        fingerprint,
        model_id,
        launch: Some(launch),
    } = bindings.spec(&work).unwrap()
    else {
        panic!("a TensorRT-LLM spec");
    };
    assert_eq!(fingerprint, "1.2.1");
    assert_eq!(model_id, launch.served_model_name);
    assert_eq!(Some(launch.port), endpoint.port());
    assert_eq!(launch.max_tokens, 29_127, "Qwen3-4B in BF16 with 4 GiB");
    assert_eq!(launch.version, "1.2.1");
    let dir = std::path::PathBuf::from(&launch.launch_dir);
    assert_eq!(dir, root.join(work.incarnation()));
    assert!(!dir.exists(), "Initialize creates it");
    let rendered = capyctl_adapters::tensorrt_llm::render_command(&launch).unwrap();
    assert!(!rendered.env.keys().any(|name| name.contains("KEY")));
    // Initialize makes it; stop evidence removes it, never the checkpoint
    // its link names.
    capyctl_adapters::tensorrt_llm::prepare_launch_dir(&launch).unwrap();
    assert!(launch.model_link().is_symlink());
    bindings.launch_gone(work.incarnation());
    assert!(!dir.exists());
    assert!(checkpoint.path().join("config.json").is_file());
    assert!(root.is_dir(), "the root itself stays");
}

/// A `restart_only` vLLM deployment on a profile that registered LMCache
/// (vLLM 0.32.0, LMCache 0.5.6), so the store plans its server.
fn lmcache_work(edit: impl FnOnce(&mut Value)) -> InitializeWork {
    let source: Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .expect("fixture JSON parses");
    let mut host = source["input"]["host"].clone();
    let profile = &mut host["runtime_profiles"]["local"];
    profile["build_fingerprint"] = json!("0.32.0");
    profile["lmcache"] =
        json!({"version": "0.5.6", "digest": format!("sha256:{}", "a".repeat(64))});
    let mut deployment = source["input"]["deployment"].clone();
    deployment["residency"] = json!("restart_only");
    deployment["lmcache_pool"] = json!("1GiB");
    edit(&mut deployment);
    admit(&deployment, &host)
}

// T45: a launch the store planned LMCache on for carries a server to start
// before its engine: the grant's ports and pool, `lmcache` beside the
// engine's executable, its log beside the engine's and its private
// directory in the role's root, removed once the launch is proved gone.
// Without a private root the launch is refused; one planned off carries the
// store's reason and starts nothing.
#[test]
fn a_granted_launch_starts_its_server_from_the_grant() {
    use capyctl_adapters::lmcache::{LmcacheLaunch, LmcacheReport};
    use std::os::unix::fs::DirBuilderExt;
    let work = lmcache_work(|_| {});
    let plan = work
        .lmcache()
        .expect("the store planned the launch's LMCache");
    let grant = *plan
        .grant()
        .unwrap_or_else(|| panic!("planned on: {:?}", plan.planned));
    assert!(
        bindings().spec(&work).is_err(),
        "no private LMCache root, no launch"
    );
    let state = tempfile::tempdir().unwrap();
    let root = state.path().join("lmcache");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .unwrap();
    let bindings = bindings().with_lmcache_root(root.clone());
    let AdapterSpec::Vllm {
        lmcache: Some(lmcache),
        ..
    } = bindings.spec(&work).unwrap()
    else {
        panic!("a vLLM spec with its LMCache state");
    };
    let Some(LmcacheLaunch::Start(server)) = lmcache.launch() else {
        panic!("a server to start");
    };
    let executable = std::path::Path::new(&work.effective().profile.executable);
    assert_eq!(
        server.lmcache_bin,
        executable.parent().unwrap().join("lmcache")
    );
    assert_eq!(
        (server.rpc_port, server.http_port),
        (grant.rpc_port, grant.http_port)
    );
    assert_eq!(server.pool_gib, 1);
    assert_eq!(server.pool_bytes(), grant.pool_bytes);
    assert!(!server.required);
    assert!(server
        .path
        .starts_with(&executable.parent().unwrap().to_string_lossy().into_owned()));
    assert_eq!(server.config_dir, root.join(work.incarnation()));
    assert!(server
        .log
        .as_ref()
        .is_some_and(|log| log.to_string_lossy().ends_with(".lmcache.log")));
    assert_eq!(
        server.start_bound.as_millis(),
        u128::from(capyctl_config::lmcache::SERVER_START_BOUND_MS)
    );
    assert_eq!(lmcache.report(), None, "nothing happened yet");
    // SGLang's connector writes its file there; the gone launch's goes.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&server.config_dir)
        .unwrap();
    bindings.launch_gone(work.incarnation());
    assert!(!server.config_dir.exists());
    assert!(root.is_dir(), "the root itself stays");

    let off = lmcache_work(|deployment| {
        deployment.as_object_mut().unwrap().remove("lmcache_pool");
        deployment["lmcache"] = json!("off");
    });
    let AdapterSpec::Vllm {
        lmcache: Some(lmcache),
        ..
    } = bindings.spec(&off).unwrap()
    else {
        panic!("a vLLM spec with its LMCache state");
    };
    assert_eq!(lmcache.launch(), None);
    assert!(matches!(
        lmcache.report(),
        Some(LmcacheReport::Off {
            reason: capyctl_config::lmcache::LmcacheOffReason::Disabled,
            connector_failed: false,
            ..
        })
    ));
}
