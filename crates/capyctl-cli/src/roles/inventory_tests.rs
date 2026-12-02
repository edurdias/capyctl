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

    fn bindings(
        &self,
        clock: ServiceClock,
        log_dir: PathBuf,
        runtime_dir: PathBuf,
    ) -> Arc<dyn EngineBindings> {
        EnvEngineProvider::new().bindings(clock, log_dir, runtime_dir)
    }

    fn bindings_for_host(
        &self,
        clock: ServiceClock,
        log_dir: PathBuf,
        runtime_dir: PathBuf,
        device_totals: BTreeMap<u32, i64>,
        memory: crate::host_observation::MemoryReader,
        placement_inventory_digest: Option<String>,
    ) -> Arc<dyn EngineBindings> {
        let bindings = EnvEngineProvider::new().bindings_for_host(
            clock,
            log_dir,
            runtime_dir,
            device_totals,
            memory,
            placement_inventory_digest,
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
