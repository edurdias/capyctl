//! CPU-only boot-to-launch coverage; this does not qualify a native engine recipe.

use super::*;
use std::collections::BTreeMap;
use std::sync::Mutex;

use capyctl_adapters::resolve::AdapterSpec;
use capyctl_store::lifecycle::DeploymentFence;
use serde_json::json;

const HOST_ID: &str = "inventory-host";
const GPU_UUID: &str = "GPU-09631200-fdff-a345-295f-a1a6f84b2f84";

struct InventoryProvider {
    installation: EngineInstallation,
    bindings: Mutex<Option<Arc<dyn EngineBindings>>>,
}

impl EngineProvider for InventoryProvider {
    fn installation(&self) -> Result<EngineInstallation, ProviderError> {
        Ok(self.installation.clone())
    }

    fn bindings_for_host(
        &self,
        clock: ServiceClock,
        log_dir: PathBuf,
        runtime_dir: PathBuf,
        device_totals: BTreeMap<u32, i64>,
        memory: crate::host_observation::MemoryReader,
        placement_inventory: Option<capyctl_config::effective::HostPolicy>,
    ) -> Arc<dyn EngineBindings> {
        let bindings = EnvEngineProvider::new().bindings_for_host(
            clock,
            log_dir,
            runtime_dir,
            device_totals,
            memory,
            placement_inventory,
        );
        *self.bindings.lock().unwrap() = Some(bindings.clone());
        bindings
    }

    fn tools_factory(&self) -> ToolsFactory {
        capyctl_testkit::fake_tools_factory()
    }
}

fn inventory(digest: char) -> InventoryPublication {
    InventoryPublication {
        host_id: HOST_ID.into(),
        digest: digest.to_string().repeat(64),
        physical_gpu_uuids: BTreeMap::from([(0, GPU_UUID.into())]),
        product_names: BTreeMap::new(),
    }
}

fn first_boot_inventory(_: &Path, _: Option<&GpuSample>) -> Option<InventoryPublication> {
    Some(inventory('a'))
}

fn second_boot_inventory(_: &Path, _: Option<&GpuSample>) -> Option<InventoryPublication> {
    Some(inventory('b'))
}

async fn boot(
    state: &Path,
    provider: Arc<InventoryProvider>,
    collector: InventoryCollector,
) -> App {
    start_standalone_in(
        state,
        None,
        provider,
        crate::host_observation::fixed_memory(32 << 30, 32 << 30),
        no_gpu(),
        collector,
        &ModelOverrides::default(),
        &no_overrides(),
        ConfigHome::Isolated(state.join(".config")),
    )
    .await
    .expect("standalone boots with the stated inventory")
}

// T22 T33 — SPEC §3: a kept revision retains its historical host facts, but
// its first launch after a reboot must assert this boot's inventory publication.
// Only the digest changes (as a changed kernel boot id would); a changed host
// name is a different condition already refused by check_host_name.
#[tokio::test]
async fn a_kept_sglang_deployments_first_launch_uses_the_current_boot_inventory() {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    let models = root.path().join("models");
    let checkpoint = models.join("kept");
    std::fs::create_dir_all(&checkpoint).unwrap();
    std::fs::write(checkpoint.join("config.json"), "{}").unwrap();
    std::fs::write(checkpoint.join("tokenizer.json"), "{}").unwrap();
    let mut installation = capyctl_testkit::fake_installation();
    installation.engine = Engine::Sglang;
    installation.build_fingerprint = "0.5.20".into();
    installation.engine_config = json!({"memory": {"kv_cache": "256MiB"}});
    installation.models_root = models;
    let provider = Arc::new(InventoryProvider {
        installation,
        bindings: Mutex::new(None),
    });

    let first = boot(root.path(), provider.clone(), first_boot_inventory).await;
    let first_host = first.host_document();
    assert_eq!(first_host["name"], HOST_ID);
    assert_eq!(first_host["device_inventory_digest"], "a".repeat(64));
    let deployment = first
        .deploy(
            "kept",
            ModelSource::Local {
                path: checkpoint.to_string_lossy().into_owned(),
            },
        )
        .expect("create the SGLang deployment on the first boot");
    let first_effective = first
        .store
        .effective_configuration(&deployment)
        .unwrap()
        .unwrap();
    assert_eq!(
        first_effective.effective["host"]["device_inventory_digest"],
        first_host["device_inventory_digest"]
    );
    first.shutdown().await.expect("join the first boot");

    let second = boot(root.path(), provider.clone(), second_boot_inventory).await;
    let second_host = second.host_document();
    assert_eq!(second_host["name"], first_host["name"]);
    assert_eq!(second_host["device_inventory_digest"], "b".repeat(64));
    let kept = second
        .store
        .effective_configuration(&deployment)
        .unwrap()
        .unwrap();
    assert_eq!(kept.revision, first_effective.revision);
    assert_eq!(
        kept.effective["host"]["device_inventory_digest"], first_host["device_inventory_digest"],
        "the regression must exercise a kept revision, not a newly resolved one"
    );
    let bindings = provider.bindings.lock().unwrap().clone().unwrap();
    second.shutdown().await.expect("join the second boot");

    // Extract the real store's first InitializeWork after joining the worker,
    // so no coordinator races this CPU-only test or constructs an engine.
    let store = Store::open(&root.path().join("server/srv.sqlite3")).unwrap();
    let session = store.begin_coordinator_session().unwrap();
    let fence = DeploymentFence {
        deployment_id: deployment.clone(),
        revision: kept.revision,
        generation: store
            .get_deployment(&deployment)
            .unwrap()
            .unwrap()
            .current_generation,
    };
    let now = capyctl_protocol::now_unix_ms();
    store
        .accept_start(&session, &fence, now, now + 10_000)
        .expect("accept the kept deployment's first start");
    let work = store
        .next_initialize(&session)
        .unwrap()
        .expect("the first start plans InitializeWork");
    assert_eq!(work.fence().deployment_id, deployment);
    let AdapterSpec::Sglang { frozen, .. } =
        bindings.spec(&work).expect("build the production spec")
    else {
        panic!("the kept deployment declares SGLang");
    };
    assert_eq!(
        frozen.metadata().placement_digest.as_deref(),
        second_host["device_inventory_digest"].as_str(),
        "the first kept-deployment launch must use this boot's publication, not the revision's historical digest"
    );
    assert_eq!(
        work.effective().host.device_inventory_digest.as_deref(),
        first_host["device_inventory_digest"].as_str(),
        "constructing a launch must not change its historical acceptance snapshot"
    );
    let descriptor = initialize_descriptor(*frozen.clone()).await;
    assert_eq!(
        descriptor["placement_digest"], second_host["device_inventory_digest"],
        "Initialize must hand the current publication to the guarded entry"
    );
    assert_eq!(
        store
            .effective_configuration(&deployment)
            .unwrap()
            .unwrap()
            .effective["host"]["device_inventory_digest"],
        first_host["device_inventory_digest"],
        "the stored revision remains a record of the first boot's acceptance"
    );
}

// T22: an explicit administrator digest/UUID pin remains the descriptor's
// assertion even when collection publishes different evidence. The native gate,
// not publication, must corroborate that pin.
#[tokio::test]
async fn explicit_inventory_pins_reach_the_initialize_descriptor_unchanged() {
    let source: serde_json::Value = serde_json::from_str(include_str!(
        "../../../capyctl-config/tests/fixtures/effective-sglang-golden.json"
    ))
    .unwrap();
    let mut host = source["input"]["host"].clone();
    host["device_inventory_digest"] = json!("c".repeat(64));
    host["resource_policy"]["devices"]["gpu0"]["physical_gpu_uuid"] = json!(GPU_UUID);
    let mut observed = inventory('b');
    observed
        .physical_gpu_uuids
        .insert(0, "GPU-19631200-fdff-a345-295f-a1a6f84b2f84".into());
    crate::device_inventory::publish_host(&mut host, Some(&observed));
    let deployment = &source["input"]["deployment"];
    let effective = capyctl_config::effective::resolve_effective(deployment, &host).unwrap();
    let store = Store::open_in_memory().unwrap();
    let session = store.begin_coordinator_session().unwrap();
    let observations: Vec<_> = effective
        .host
        .domains
        .keys()
        .map(|domain| capyctl_domain::resources::MemoryObservation {
            domain: domain.clone(),
            capacity_bytes: 1_i64 << 50,
            available_bytes: 1_i64 << 50,
            sampled_at_ms: 1000,
            outside_processes: None,
        })
        .collect();
    store
        .import_resource_policy(&session, &effective.host, &observations, 1000)
        .unwrap();
    let receipt = store
        .create_stopped_managed_configuration(
            &session,
            "owner",
            "toy",
            &json!({"config": deployment}).to_string(),
            &host,
            1700,
        )
        .unwrap();
    let fence = DeploymentFence {
        deployment_id: receipt.deployment_id,
        revision: receipt.revision,
        generation: receipt.generation,
    };
    store.accept_start(&session, &fence, 1800, 10_000).unwrap();
    let work = store.next_initialize(&session).unwrap().unwrap();
    let binding = capyctl_controller::engine_bindings::ProfileBindings::new(
        PathBuf::from("/tmp/inventory-pin-logs"),
        PathBuf::from("/tmp/inventory-pin-runtime"),
    )
    .with_placement_inventory(Some(effective.host));
    let AdapterSpec::Sglang { frozen, .. } = binding.spec(&work).unwrap() else {
        panic!("SGLang fixture");
    };
    assert_eq!(
        frozen.metadata().device.physical_gpu_uuid.as_deref(),
        Some(GPU_UUID)
    );
    let descriptor = initialize_descriptor(*frozen).await;
    assert_eq!(descriptor["placement_digest"], "c".repeat(64));
    assert!(descriptor["public_settings"]["device"]
        .get("physical_gpu_uuid")
        .is_none());
    assert_ne!(descriptor["placement_digest"], observed.digest);
}

#[derive(Default)]
struct CaptureDescriptor(Mutex<Option<serde_json::Value>>);

impl capyctl_adapters::traits::OwnedProcessLaunch for CaptureDescriptor {
    fn spawn_durable(
        &self,
        _: &str,
        _: &capyctl_adapters::traits::RenderedCommand,
    ) -> Result<capyctl_domain::completion::ProcessIdentity, capyctl_adapters::traits::RuntimeError>
    {
        panic!("Initialize must use protected descriptors")
    }

    fn spawn_durable_protected(
        &self,
        _: &str,
        _: &capyctl_adapters::traits::RenderedCommand,
        descriptors: &capyctl_adapters::protected::ProtectedLaunchDescriptors,
    ) -> Result<capyctl_domain::completion::ProcessIdentity, capyctl_adapters::traits::RuntimeError>
    {
        use std::io::{Read, Seek};
        use std::os::fd::FromRawFd;
        for fd in descriptors.numbers() {
            // SAFETY: dup returns a new descriptor owned by this File.
            let duplicate = unsafe { libc::dup(fd) };
            assert!(duplicate >= 0);
            let mut file = unsafe { std::fs::File::from_raw_fd(duplicate) };
            let mut contents = String::new();
            file.read_to_string(&mut contents).unwrap();
            file.rewind().unwrap();
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) {
                if value["kind"] == "sglang_private_launch" {
                    *self.0.lock().unwrap() = Some(value);
                }
            }
        }
        Err(capyctl_adapters::traits::RuntimeError::Unsupported)
    }

    fn present(
        &self,
        _: &capyctl_domain::completion::ProcessIdentity,
    ) -> capyctl_domain::completion::Presence {
        panic!("capture starts no process")
    }

    fn observe_group(
        &self,
        _: &capyctl_domain::completion::ProcessIdentity,
    ) -> Result<
        Vec<capyctl_domain::completion::ProcessIdentity>,
        capyctl_adapters::traits::RuntimeError,
    > {
        panic!("capture starts no process")
    }

    fn terminate_owned(
        &self,
        _: &[capyctl_domain::completion::ProcessIdentity],
        _: std::time::Duration,
    ) -> Result<(), capyctl_adapters::traits::RuntimeError> {
        panic!("capture starts no process")
    }
}

async fn initialize_descriptor(frozen: capyctl_domain::launch::NativeLaunch) -> serde_json::Value {
    use capyctl_adapters::traits::{EngineAdapter, RuntimeAction, RuntimeCommand, RuntimeError};
    use capyctl_domain::completion::{ExecutionIdentities, StepExecutionContext, TransitionToken};
    let now = capyctl_protocol::now_unix_ms();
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
            binding_id: frozen.metadata().binding_id.clone(),
            incarnation: frozen.metadata().incarnation.clone(),
            issued_at_ms: now - 1,
            deadline_ms: now + 30_000,
            identities: ExecutionIdentities::OwnedLaunch,
            completion_target: None,
            grant_id: Some("inventory-contract".into()),
            launch_settings: Some(capyctl_domain::launch::LaunchSettings::Sglang(
                frozen.settings().clone(),
            )),
        },
    };
    let capture = Arc::new(CaptureDescriptor::default());
    let adapter = capyctl_adapters::sglang::SglangAdapter::from_frozen(&frozen, None)
        .unwrap()
        .with_credentials("inference-test".into(), "admin-test".into())
        .with_launch(frozen)
        .with_tools(capture.clone())
        .with_wrapper(Path::new("/usr/bin/true").canonicalize().unwrap())
        .with_session("01K00000000000000000000006");
    assert!(matches!(
        adapter.execute_persisted(&command).await,
        Err(RuntimeError::Unsupported)
    ));
    let descriptor = capture
        .0
        .lock()
        .unwrap()
        .take()
        .expect("Initialize reached protected spawn");
    descriptor
}
