//! Starting a deployment standalone created for itself, and starting with no
//! engine at all when this host has none.
//!
//! Standalone declares a restart-only deployment, so its binding is identified by
//! the recipe and host it was admitted against rather than by a qualification. The
//! start path must accept that identity: a validator that only recognises the
//! qualified shape reports the store as corrupt and no deployment can ever run.

mod support;

use keystone_config::effective::ModelSource;
use keystone_controller::LifecyclePort as _;

use keystone_config::engine_policy::Engine;
use keystone_controller::EngineProvider;
use std::sync::Arc;
use support::{boot, boot_configured, safe_state_dir};

#[tokio::test]
async fn a_declared_deployment_accepts_a_start_command() {
    let dir = safe_state_dir();
    let app = boot(dir.path()).await;
    let id = app
        .deploy(
            "declared-start",
            ModelSource::Local {
                path: "/models/declared-start".into(),
            },
        )
        .expect("standalone creates its own deployment");

    let started = app
        .controller
        .request_transition(&id, keystone_domain::LifecycleAction::Start)
        .await;

    // The command's own acceptance is what is under test. What the runtime does
    // afterwards is the launcher's business and is covered elsewhere.
    match started {
        Ok(_) => {}
        Err(error) => panic!("start was refused before it reached the runtime: {error:?}"),
    }
}

/// T02, SPEC §8 (amended 2026-10-01): a role with no engine starts, publishes
/// no profile and places nothing; it tells the operator how to add one.
#[tokio::test]
async fn standalone_boots_without_an_engine_and_places_nothing() {
    let dir = safe_state_dir();
    std::env::remove_var("KEYSTONE_VLLM_BIN");
    std::env::remove_var("KEYSTONE_SGLANG_BIN");
    std::env::remove_var("KEYSTONE_TENSORFOLD_BIN");
    std::env::remove_var("KEYSTONE_MODELS_ROOT");
    let app = keystone_cli::roles::start_standalone_with_config_home(
        dir.path(),
        &dir.path().join(".config"),
    )
    .await
    .expect("a role with no engine starts");
    assert!(app.profiles().is_empty());
    assert_eq!(app.installation_view(), serde_json::Value::Null);
    let refused = app
        .deploy(
            "m",
            ModelSource::Local {
                path: "/models/m".into(),
            },
        )
        .expect_err("nothing is placed on a role with no engine");
    assert!(
        refused.to_string().contains("keystone engine add"),
        "{refused}"
    );
    let _ = app.shutdown().await;
}

/// SPEC §7: standalone derives its limits from the host capacity it observes.
/// The suite states that capacity explicitly (`support::test_memory`), so the
/// policy and the default deployment's footprints are the same on every
/// machine; found 2026-09-23, `a1_gate` and three standalone tests failed on
/// control-host only because little memory was free there.
#[tokio::test]
async fn standalone_limits_follow_the_stated_capacity_not_the_suite_machine() {
    let dir = safe_state_dir();
    let app = boot(dir.path()).await;
    let id = app
        .deploy(
            "stated-capacity",
            ModelSource::Local {
                path: "/models/stated-capacity".into(),
            },
        )
        .expect("standalone creates its own deployment");
    let effective = app
        .store
        .effective_configuration(&id)
        .unwrap()
        .expect("the deployment has an effective revision")
        .effective;
    // 50% of the stated 32 GiB, whatever this machine has free.
    assert_eq!(
        effective["host"]["domains"]["unified"]["managed_limit"],
        support::TEST_CAPACITY_BYTES / 100 * 50,
        "{effective}"
    );
}

/// T03 (SPEC §15.3): a standalone document that states a setting the role
/// would silently ignore is refused at boot, before any side effect, and the
/// refusal names the field. Here an operator-written `server.tls` block that is
/// not the value an older generator wrote: the standalone listeners serve plain
/// HTTP on loopback.
#[tokio::test]
async fn standalone_refuses_a_document_stating_settings_it_does_not_honour() {
    let dir = safe_state_dir();
    let (path, _) =
        keystone_config::generate_default(keystone_config::ConfigKind::Standalone, dir.path())
            .unwrap();
    let text = std::fs::read_to_string(&path).unwrap().replace(
        "  listeners:\n",
        "  tls:\n    mode: managed\n    identity_dir: /nowhere\n  listeners:\n",
    );
    std::fs::write(&path, text).unwrap();
    let error = keystone_cli::roles::start_standalone_with_config_home(
        dir.path(),
        &dir.path().join(".config"),
    )
    .await
    .err()
    .expect("an ignored setting must refuse the boot");
    let said = error.to_string();
    assert!(said.contains("server.tls"), "{said}");
    assert!(
        !dir.path().join("server").join("srv.sqlite3").exists(),
        "refused before the store was opened"
    );
}

/// The standalone document exactly as the generator before this change wrote it
/// (`defaults.rs` at de458e1), with its `server.tls` block.
fn legacy_generated(state: &str) -> String {
    format!(
        "schema_version: 1\n\
         kind: standalone\n\
         name: local\n\
         server:\n\
         \x20 name: local\n\
         \x20 state_dir: \"{state}/server\"\n\
         \x20 listeners:\n\
         \x20   management:\n\
         \x20     bind: \"127.0.0.1:7443\"\n\
         \x20     authentication: admin_token\n\
         \x20   inference:\n\
         \x20     bind: \"127.0.0.1:8443\"\n\
         \x20     authentication: api_key\n\
         \x20 tls:\n\
         \x20   mode: managed\n\
         \x20   identity_dir: \"{state}/identity\"\n\
         host:\n\
         \x20 name: local\n\
         \x20 state_dir: \"{state}/host\"\n\
         \x20 connection: embedded\n\
         \x20 resource_policy:\n\
         \x20   allowed_devices: auto\n\
         \x20   memory:\n\
         \x20     accounting: auto\n\
         \x20     system:\n\
         \x20       managed_limit: auto\n\
         \x20       free_reserve: auto\n\
         \x20 runtime_profiles: {{}}\n"
    )
}

/// T03 (SPEC §15.2, R13): an installation whose `standalone.yaml` an older keystone
/// generated still starts. Its `server.tls` block is reported as ignored and
/// kept. The role never rewrites the document (owner decision 2026-09-29): its
/// loopback inference bind is honoured as written, and no backup appears.
#[tokio::test]
async fn standalone_starts_from_a_document_an_older_generator_wrote() {
    let dir = safe_state_dir();
    let (path, _) =
        keystone_config::generate_default(keystone_config::ConfigKind::Standalone, dir.path())
            .unwrap();
    let legacy = legacy_generated(&dir.path().to_string_lossy());
    std::fs::write(&path, &legacy).unwrap();

    let app = boot(dir.path()).await;

    let notices = app.config_notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains("server.tls") && notices[0].contains("ignored"),
        "{notices:?}"
    );
    assert_eq!(app.inference_bind().to_string(), "127.0.0.1:8443");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), legacy);
    assert!(!path.with_file_name("standalone.yaml.pre-0.1.0").exists());
    let _ = app.shutdown().await;
}

/// T02 T37 (design §9): a new standalone installation binds inference on every
/// interface (the API key stays required); the role reads it from its document.
#[tokio::test]
async fn standalone_binds_inference_on_every_interface_by_default() {
    let dir = safe_state_dir();
    let app = boot(dir.path()).await;
    assert_eq!(app.inference_bind().to_string(), "0.0.0.0:8443");
    assert!(app
        .deps()
        .inference_keys
        .as_ref()
        .unwrap()
        .accepts(&support::default_key(dir.path())));
}

/// Serve `router` on a free loopback port and return `GET /v1/models`'s
/// status for each `Authorization` header.
async fn models_status(router: axum::Router, headers: &[Option<String>]) -> Vec<u16> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let client = reqwest::Client::new();
    let mut statuses = Vec::new();
    for header in headers {
        let mut request = client.get(format!("http://{address}/v1/models"));
        if let Some(value) = header {
            request = request.header("authorization", value);
        }
        statuses.push(request.send().await.unwrap().status().as_u16());
    }
    server.abort();
    statuses
}

/// T62 T02 T37 (ADR 0050): a fresh installation serves only its generated
/// per-install key; the constant `keystone-local` key is never accepted.
#[tokio::test]
async fn a_fresh_installation_accepts_no_constant_key() {
    use keystone_cli::exposure::InferenceAuth;
    let dir = safe_state_dir();
    let app = boot(dir.path()).await;
    assert_eq!(app.inference_auth(), InferenceAuth::ApiKey);
    let generated = std::fs::read_to_string(dir.path().join("identity/credentials"))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("api_key: "))
        .unwrap()
        .to_owned();
    assert!(generated
        .strip_prefix("inference_")
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())));
    assert_eq!(
        app.deps().inference_keys.as_ref().unwrap().list().unwrap()[0].name,
        "default"
    );
    let router = app.inference_router("0.0.0.0:8443".parse().unwrap(), InferenceAuth::ApiKey);
    let statuses = models_status(
        router,
        &[
            None,
            Some("Bearer keystone-local".into()),
            Some(format!("Bearer {generated}")),
        ],
    )
    .await;
    assert_eq!(statuses, [401, 401, 200]);
    let _ = app.shutdown().await;
}

/// T03 T37 (design §9): `listeners.inference.authentication: none` in the
/// document turns the key off; the router then serves without a key.
#[tokio::test]
async fn a_document_may_turn_inference_authentication_off() {
    use keystone_cli::exposure::InferenceAuth;
    let dir = safe_state_dir();
    let (path, _) =
        keystone_config::generate_default(keystone_config::ConfigKind::Standalone, dir.path())
            .unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("authentication: api_key"), "{text}");
    std::fs::write(
        &path,
        text.replace("authentication: api_key", "authentication: none"),
    )
    .unwrap();
    let app = boot(dir.path()).await;
    assert_eq!(app.inference_auth(), InferenceAuth::None);
    let router = app.inference_router("127.0.0.1:8443".parse().unwrap(), InferenceAuth::None);
    assert_eq!(models_status(router, &[None]).await, [200]);
    let _ = app.shutdown().await;
}

/// T03 (design §9): the document's inference bind is the one the role binds,
/// for example a tailnet address or loopback, on the first start of fresh
/// state as on any other (owner decision 2026-09-29).
#[tokio::test]
async fn standalone_binds_the_inference_address_its_document_states() {
    for bind in ["100.64.0.5:8443", "127.0.0.1:8443"] {
        let dir = safe_state_dir();
        let explicit = dir.path().join("explicit.yaml");
        let text = legacy_generated(&dir.path().to_string_lossy())
            .replace("\"127.0.0.1:8443\"", &format!("\"{bind}\""));
        std::fs::write(&explicit, &text).unwrap();
        let app = boot_configured(dir.path(), &explicit)
            .await
            .expect("a valid explicit document boots");
        assert_eq!(app.inference_bind().to_string(), bind);
        assert_eq!(std::fs::read_to_string(&explicit).unwrap(), text);
    }
}

/// T03 (design §9, owner rule): `--listen` wins over `KEYSTONE_INFERENCE_ADDR`,
/// which wins over the document, for the server and standalone roles alike
/// (one function decides both). The deprecated
/// `KEYSTONE_STANDALONE_INFERENCE_ADDR` is read after `KEYSTONE_INFERENCE_ADDR`. Any
/// unicast address with a port is accepted; a multicast address or port 0 is
/// refused, naming the variable.
#[test]
fn listen_beats_environment_beats_document() {
    use keystone_cli::roles::{
        deprecated_inference_env_warning, effective_inference_address,
        DEPRECATED_INFERENCE_ADDR_ENV, INFERENCE_ADDR_ENV,
    };
    use std::net::SocketAddr;
    let standalone: SocketAddr = "0.0.0.0:8443".parse().unwrap();
    // The server's document bind, as the server parses it.
    let server = keystone_config::remote_roles::ServerConfig::parse(
        &keystone_config::remote_roles::ServerConfig::template(std::path::Path::new(
            "/srv/keystone",
        ))
        .replace("0.0.0.0:8443", "100.64.0.9:8443"),
    )
    .unwrap()
    .inference;
    assert_eq!(server.to_string(), "100.64.0.9:8443");
    std::env::remove_var(INFERENCE_ADDR_ENV);
    std::env::remove_var(DEPRECATED_INFERENCE_ADDR_ENV);
    for doc in [standalone, server] {
        assert_eq!(effective_inference_address(doc, None).unwrap(), doc);
        std::env::set_var(INFERENCE_ADDR_ENV, "100.64.0.5:8443");
        assert_eq!(
            effective_inference_address(doc, None).unwrap().to_string(),
            "100.64.0.5:8443"
        );
        assert_eq!(
            effective_inference_address(doc, Some("127.0.0.1:1".parse().unwrap()))
                .unwrap()
                .to_string(),
            "127.0.0.1:1"
        );
        std::env::remove_var(INFERENCE_ADDR_ENV);
    }
    assert_eq!(deprecated_inference_env_warning(None), None);
    std::env::set_var(DEPRECATED_INFERENCE_ADDR_ENV, "127.0.0.1:2");
    assert_eq!(
        effective_inference_address(standalone, None)
            .unwrap()
            .to_string(),
        "127.0.0.1:2"
    );
    assert!(deprecated_inference_env_warning(None)
        .unwrap()
        .contains("KEYSTONE_STANDALONE_INFERENCE_ADDR is deprecated; use KEYSTONE_INFERENCE_ADDR"));
    std::env::set_var(INFERENCE_ADDR_ENV, "127.0.0.1:3");
    assert_eq!(
        effective_inference_address(standalone, None)
            .unwrap()
            .to_string(),
        "127.0.0.1:3"
    );
    assert!(deprecated_inference_env_warning(None)
        .unwrap()
        .contains("ignored"));
    std::env::remove_var(DEPRECATED_INFERENCE_ADDR_ENV);
    for bad in ["224.0.0.1:8443", "0.0.0.0:0", "nonsense"] {
        std::env::set_var(INFERENCE_ADDR_ENV, bad);
        let error = effective_inference_address(standalone, None).unwrap_err();
        assert!(error.to_string().contains(INFERENCE_ADDR_ENV), "{error}");
    }
    std::env::remove_var(INFERENCE_ADDR_ENV);
    assert!(effective_inference_address(standalone, Some("0.0.0.0:0".parse().unwrap())).is_err());
    assert!(effective_inference_address(standalone, Some("224.0.0.1:1".parse().unwrap())).is_err());
}

/// T03 (SPEC §15.3): the current generated document reports nothing ignored.
#[tokio::test]
async fn standalone_reports_nothing_ignored_for_the_current_generated_document() {
    let dir = safe_state_dir();
    let app = boot(dir.path()).await;
    assert!(
        app.config_notices().is_empty(),
        "{:?}",
        app.config_notices()
    );
}

/// Nothing a refused explicit document could have produced exists under the
/// state root: no generated document, no credentials, no store.
fn assert_untouched(state: &std::path::Path) {
    for leaf in [
        "config/standalone.yaml",
        "identity/credentials",
        "server/srv.sqlite3",
    ] {
        assert!(!state.join(leaf).exists(), "{leaf} was created");
    }
}

/// T03 (SPEC §15.2, R13): `start standalone --config` naming a file that does
/// not exist refuses, names the path, and is never replaced by the generated
/// default.
#[tokio::test]
async fn an_explicit_standalone_document_that_is_missing_refuses_without_fallback() {
    let dir = safe_state_dir();
    let missing = dir.path().join("elsewhere").join("standalone.yaml");
    let error = boot_configured(dir.path(), &missing)
        .await
        .err()
        .expect("a missing explicit document refuses the boot");
    assert!(
        matches!(error, keystone_cli::roles::StartError::Config(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("does not exist"), "{error}");
    assert_eq!(
        keystone_cli::output::StructuredError::from(error).code,
        "invalid_config"
    );
    assert_untouched(dir.path());
}

/// T03 (SPEC §§15.2, 15.3, R13): an invalid explicit document (here a
/// duplicate key) refuses, even when a valid implicit document exists; the
/// implicit one is not used in its place and neither file is rewritten.
#[tokio::test]
async fn an_explicit_standalone_document_that_is_invalid_is_not_replaced_by_the_implicit_one() {
    let dir = safe_state_dir();
    let (implicit, _) =
        keystone_config::generate_default(keystone_config::ConfigKind::Standalone, dir.path())
            .unwrap();
    let implicit_before = std::fs::read_to_string(&implicit).unwrap();
    let explicit = dir.path().join("explicit.yaml");
    let invalid = "schema_version: 1\nkind: standalone\nname: local\nname: again\n";
    std::fs::write(&explicit, invalid).unwrap();
    let error = boot_configured(dir.path(), &explicit)
        .await
        .err()
        .expect("an invalid explicit document refuses the boot");
    assert!(
        matches!(error, keystone_cli::roles::StartError::Config(_)),
        "{error:?}"
    );
    assert_eq!(std::fs::read_to_string(&explicit).unwrap(), invalid);
    assert_eq!(std::fs::read_to_string(&implicit).unwrap(), implicit_before);
    assert!(!dir.path().join("server/srv.sqlite3").exists());
}

/// T03 (SPEC §15.3): an explicit document naming another state directory is
/// refused before any side effect; the state root comes from the environment.
#[tokio::test]
async fn an_explicit_standalone_document_naming_another_state_dir_refuses() {
    let dir = safe_state_dir();
    let explicit = dir.path().join("explicit.yaml");
    std::fs::write(
        &explicit,
        "schema_version: 1\nkind: standalone\nname: local\nserver:\n  name: local\n  state_dir: /somewhere/else\n",
    )
    .unwrap();
    let error = boot_configured(dir.path(), &explicit)
        .await
        .err()
        .expect("another state directory refuses the boot");
    assert!(error.to_string().contains("server.state_dir"), "{error}");
    assert_untouched(dir.path());
}

/// T02 T03 (SPEC §15.2, R13): a valid explicit document is the one honoured.
/// On a state root that has never served, the boot creates the protected
/// credentials once and the store, but generates no implicit document. The
/// explicit document here is the legacy generated shape, whose `server.tls`
/// block is reported as ignored, which shows it is the file that was read.
#[tokio::test]
async fn standalone_honours_a_valid_explicit_document() {
    let dir = safe_state_dir();
    let explicit = dir.path().join("explicit.yaml");
    let text = legacy_generated(&dir.path().to_string_lossy());
    std::fs::write(&explicit, &text).unwrap();

    let app = boot_configured(dir.path(), &explicit)
        .await
        .expect("a valid explicit document boots");

    let notices = app.config_notices();
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("server.tls"), "{notices:?}");
    // Owner decision 2026-09-29: the role never rewrites the document.
    assert_eq!(std::fs::read_to_string(&explicit).unwrap(), text);
    assert!(
        !dir.path().join("config/standalone.yaml").exists(),
        "no implicit document is generated beside an explicit one"
    );
    let credentials = dir.path().join("identity/credentials");
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(
        std::fs::metadata(&credentials)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let key = support::default_key(dir.path());
    assert!(!key.is_empty() && key != "keystone-local");
}

/// T03 T33 (SPEC §15.2): a state root that has served and lost its
/// credentials is not repaired by an explicit document; it refuses for
/// recovery instead of minting a new identity.
#[tokio::test]
async fn an_explicit_document_does_not_recreate_lost_credentials() {
    let dir = safe_state_dir();
    let explicit = dir.path().join("explicit.yaml");
    std::fs::write(
        &explicit,
        "schema_version: 1\nkind: standalone\nname: local\n",
    )
    .unwrap();
    let app = boot_configured(dir.path(), &explicit)
        .await
        .expect("first boot");
    let _ = app.shutdown().await;
    std::fs::remove_file(dir.path().join("identity/credentials")).unwrap();
    let error = boot_configured(dir.path(), &explicit)
        .await
        .err()
        .expect("lost credentials refuse the boot");
    assert!(
        matches!(error, keystone_cli::roles::StartError::MissingCredentials),
        "{error:?}"
    );
    assert!(!dir.path().join("identity/credentials").exists());
}

/// Design §1: integrated and discrete GPUs on one host are refused at boot
/// rather than published as a guess, and the refusal names its code.
// T26
#[tokio::test]
async fn standalone_refuses_mixed_integrated_and_discrete_gpus() {
    use keystone_agent::gpu_memory::{GpuDevice, GpuMemory, GpuSample};
    let dir = safe_state_dir();
    let device = |index: u32, memory: Option<GpuMemory>| GpuDevice {
        index,
        uuid: format!("GPU-{index:08}-2222-3333-4444-555555555555"),
        pci_bus_id: format!("00000000:0{index}:00.0"),
        name: "GPU".into(),
        memory,
    };
    let mixed = move || {
        Some(GpuSample {
            devices: vec![
                device(0, None),
                device(
                    1,
                    Some(GpuMemory {
                        total_bytes: 16 << 30,
                        used_bytes: 0,
                        free_bytes: 16 << 30,
                    }),
                ),
            ],
            sampled_at_ms: 1,
        })
    };
    let error = support::try_boot_with_gpu(dir.path(), mixed)
        .await
        .err()
        .expect("a mixed host must refuse to boot");
    assert!(
        matches!(error, keystone_cli::roles::StartError::GpuTopology(_)),
        "{error:?}"
    );
    assert!(error.to_string().starts_with("unsupported_gpu_topology"));
    let structured = keystone_cli::output::StructuredError::from(error);
    assert_eq!(structured.code, "unsupported_gpu_topology");
}

/// Design §1: a unified host (every device integrated) boots with today's
/// single `unified` domain.
// T26
#[tokio::test]
async fn standalone_on_a_unified_host_keeps_the_unified_shape() {
    use keystone_agent::gpu_memory::{GpuDevice, GpuSample, HostShape};
    let dir = safe_state_dir();
    let unified = || {
        Some(GpuSample {
            devices: vec![GpuDevice {
                index: 0,
                uuid: "GPU-00000000-2222-3333-4444-555555555555".into(),
                pci_bus_id: "0000000F:01:00.0".into(),
                name: "GB10".into(),
                memory: None,
            }],
            sampled_at_ms: 1,
        })
    };
    let app = support::try_boot_with_gpu(dir.path(), unified)
        .await
        .expect("a unified host boots");
    assert_eq!(app.gpu_shape, HostShape::Unified);
}

/// A 16 GB discrete card with 1.5 GiB of desktop use (the discrete-GPU laptop
/// host's shape).
fn discrete_card() -> Option<keystone_agent::gpu_memory::GpuSample> {
    use keystone_agent::gpu_memory::{GpuDevice, GpuMemory, GpuSample};
    Some(GpuSample {
        devices: vec![GpuDevice {
            index: 0,
            uuid: "GPU-00000000-2222-3333-4444-555555555555".into(),
            pci_bus_id: "00000000:01:00.0".into(),
            name: "RTX".into(),
            memory: Some(GpuMemory {
                total_bytes: 16376 << 20,
                used_bytes: 1536 << 20,
                free_bytes: (16376 - 1536) << 20,
            }),
        }],
        // Sampled now: a device reading older than the observation TTL is
        // unobserved, and the host's policy would not publish.
        sampled_at_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64,
    })
}

/// A model store holding one checkpoint whose weights are `weights` bytes (a
/// sparse file: only its size is read).
fn store_with_checkpoint(weights: u64) -> tempfile::TempDir {
    let store = safe_state_dir();
    let checkpoint = store.path().join("m");
    std::fs::create_dir(&checkpoint).unwrap();
    std::fs::write(checkpoint.join("config.json"), "{}").unwrap();
    // SPEC §13.3 / T67: a complete local source holds a config and a tokenizer file.
    std::fs::write(checkpoint.join("tokenizer.json"), "{}").unwrap();
    std::fs::File::create(checkpoint.join("model.safetensors"))
        .unwrap()
        .set_len(weights)
        .unwrap();
    store
}

// T14 T26: model-name deployment still sizes its generated declared budget.
// Placement settings must not introduce a special refusal before that walk.
#[tokio::test]
async fn standalone_llamacpp_placement_preserves_checkpoint_sizing() {
    struct SplitProvider {
        root: std::path::PathBuf,
        ports: (u16, u16),
        profile_flag: bool,
    }
    impl EngineProvider for SplitProvider {
        fn installation(
            &self,
        ) -> Result<keystone_controller::EngineInstallation, keystone_controller::ProviderError>
        {
            let mut installation = keystone_testkit::fake_installation();
            installation.engine = Engine::Llamacpp;
            installation.engine_ports = self.ports;
            installation.models_root = self.root.clone();
            installation.deep_park = false;
            if self.profile_flag {
                installation.args = vec!["--cpu-moe".into()];
            } else {
                installation.engine_config = serde_json::json!({"llamacpp": {"n_gpu_layers": 0}});
            }
            Ok(installation)
        }

        fn bindings_for_host(
            &self,
            clock: keystone_controller::coordinator::ServiceClock,
            log_dir: std::path::PathBuf,
            runtime_dir: std::path::PathBuf,
            _: std::collections::BTreeMap<u32, i64>,
            _: keystone_cli::host_observation::MemoryReader,
            _: Option<keystone_config::effective::HostPolicy>,
        ) -> Arc<dyn keystone_controller::coordinator::EngineBindings> {
            keystone_testkit::fake_bindings(clock, log_dir, runtime_dir)
        }

        fn tools_factory(&self) -> keystone_controller::coordinator::ToolsFactory {
            keystone_testkit::fake_tools_factory()
        }
    }
    for profile_flag in [false, true] {
        let dir = safe_state_dir();
        let models = safe_state_dir();
        let app = keystone_cli::roles::start_standalone_with_gpu(
            dir.path(),
            Arc::new(SplitProvider {
                root: models.path().to_path_buf(),
                ports: support::engine_ports(),
                profile_flag,
            }),
            support::test_memory(),
            Arc::new(discrete_card),
        )
        .await
        .expect("the host itself can register an installation");
        let error = app
            .deploy(
                "missing",
                ModelSource::Local {
                    path: "missing".into(),
                },
            )
            .expect_err("the missing checkpoint must still fail ordinary sizing");
        let error = error.to_string();
        assert!(
            !error.contains("llamacpp_split_memory_unsupported"),
            "{error}"
        );
        assert!(error.contains("could not be sized"), "{error}");
        assert_eq!(app.store.deployment_count().unwrap(), 0);
        assert!(app.store.pending_checkpoint_digests().unwrap().is_empty());
        assert!(!models.path().join("missing").exists());
        let _ = app.shutdown().await;
    }
}

/// Design §3, spec §5 (owner decision 2): on a discrete host the generated
/// deployment states a device request sized from the checkpoint's weights,
/// derives its phases on the GPU the picker chooses, and parks to host RAM
/// when the system domain has parked room for the copy; otherwise it parks
/// deep. The suite's 32 GiB host parks 8 GiB: a 3 GiB checkpoint's copy plus
/// the engine's host overhead fits, an 8 GiB one does not.
// T26 T23
#[tokio::test]
async fn a_discrete_standalone_sizes_its_deployment_from_the_checkpoint() {
    let gpu = discrete_card().unwrap().devices[0].memory.clone().unwrap();
    let limits = keystone_cli::standalone_config::device_limits(&gpu, 4);
    // The system domain holds 8 GiB parked here: a 2 GiB model's pinned copy
    // (1.5 x 2 GiB) plus the engine's 4 GiB fits, a 3 GiB one's does not.
    for (weights, residency) in [
        (2_i64 << 30, "host_backed"),
        (3 << 30, "deep"),
        (8 << 30, "deep"),
    ] {
        let dir = safe_state_dir();
        let store = store_with_checkpoint(weights as u64);
        let app = support::try_boot_discrete(dir.path(), discrete_card, store.path(), true)
            .await
            .expect("a discrete host boots");
        let id = app
            .deploy("m", ModelSource::Local { path: "m".into() })
            .expect("a model that fits the card deploys");
        let effective = app
            .store
            .effective_configuration(&id)
            .unwrap()
            .expect("the deployment has an effective revision")
            .effective;
        assert_eq!(effective["residency"], residency, "{effective}");
        let (request, _) =
            keystone_cli::standalone_config::device_request(weights, limits.managed_limit);
        // The card is charged the request and the engine's CUDA context and
        // graphs (ADR 0019).
        let on_card =
            request + keystone_config::effective::ENGINE_DEVICE_OVERHEAD_PLACEHOLDER_BYTES;
        let ready = &effective["resources"]["ready"]["allocations"];
        assert_eq!(ready[0]["domain"], "gpu0", "{effective}");
        assert_eq!(ready[0]["bytes"], on_card, "{effective}");
        assert_eq!(ready[1]["domain"], "system", "{effective}");
        // The startup peak on the card is the request: a derived peak of
        // weights x 2.25 plus a margin would not fit a 16 GB card.
        let cold = &effective["resources"]["cold"]["allocations"];
        assert_eq!(cold[0]["bytes"], on_card, "{effective}");
        let _ = app.shutdown().await;
    }
}

/// Spec §3, §11: a model the card can never hold is refused at deploy with the
/// numbers, under `insufficient_device_memory` (exit 4), and nothing is stored.
// T26
#[tokio::test]
async fn a_model_larger_than_the_card_is_refused_at_deploy() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(16 << 30);
    let app = support::try_boot_discrete(dir.path(), discrete_card, store.path(), true)
        .await
        .expect("a discrete host boots");
    let error = app
        .deploy("m", ModelSource::Local { path: "m".into() })
        .expect_err("a model larger than the card is refused");
    assert!(
        matches!(error, keystone_cli::roles::StartError::Template(_)),
        "{error:?}"
    );
    let structured = keystone_cli::output::StructuredError::from(error);
    assert_eq!(structured.code, "insufficient_device_memory");
    assert_eq!(
        structured.exit_code(),
        keystone_cli::output::ExitCode::INSUFFICIENT_RESOURCES
    );
    assert_eq!(
        app.store.deployment_count().unwrap(),
        0,
        "nothing is stored"
    );
}

/// Review decision (design §3): the KV cache the operator stated with
/// `KEYSTONE_KV_CACHE_BYTES` is honoured on a discrete host when it fits the card
/// with the checkpoint, and refused at deploy with the numbers and the
/// variable when it does not; it is never silently replaced by the template's.
// T26
#[tokio::test]
async fn a_discrete_standalone_honours_a_declared_kv_cache() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(3 << 30);
    let app = support::try_boot_discrete_with_kv(
        dir.path(),
        discrete_card,
        store.path(),
        true,
        Some("2GiB"),
    )
    .await
    .expect("a discrete host boots");
    let id = app
        .deploy("m", ModelSource::Local { path: "m".into() })
        .expect("a 2 GiB KV cache fits the card beside a 3 GiB checkpoint");
    let effective = app
        .store
        .effective_configuration(&id)
        .unwrap()
        .expect("the deployment has an effective revision")
        .effective;
    assert_eq!(
        effective["engine_config"]["memory"]["kv_cache_bytes"],
        2_i64 << 30,
        "{effective}"
    );
    let _ = app.shutdown().await;

    let dir = safe_state_dir();
    let app = support::try_boot_discrete_with_kv(
        dir.path(),
        discrete_card,
        store.path(),
        true,
        Some("14GiB"),
    )
    .await
    .expect("a discrete host boots");
    let error = app
        .deploy("m", ModelSource::Local { path: "m".into() })
        .expect_err("a 14 GiB KV cache does not fit a 16 GB card beside the weights");
    let text = error.to_string();
    assert!(text.contains("KEYSTONE_KV_CACHE_BYTES"), "{text}");
    let structured = keystone_cli::output::StructuredError::from(error);
    assert_eq!(structured.code, "insufficient_device_memory");
    assert_eq!(
        app.store.deployment_count().unwrap(),
        0,
        "nothing is stored"
    );
}

/// Review decision: a Hugging Face source is not refused on a discrete host
/// for being remote. Standalone decides it exactly as a unified host does, by
/// the host's own `model_sources` policy (allowed by default since the owner
/// decision of 2026-09-25); the sizing never refuses it. On a host that allows the source the
/// template states the KV cache alone and the revision is sized once the
/// download is measured (`standalone_config` tests).
// T26
#[tokio::test]
async fn a_discrete_standalone_treats_a_remote_source_as_a_unified_one_does() {
    let source = || ModelSource::HuggingFace {
        repo: "org/model".into(),
        revision: "0123456789abcdef0123456789abcdef01234567".into(),
        files: vec![],
        token_ref: None,
    };
    // Owner decision 2026-09-25: remote sources are allowed by default, so
    // both hosts accept the deployment; neither refuses it for its size.
    let dir = safe_state_dir();
    let store = store_with_checkpoint(3 << 30);
    let discrete = support::try_boot_discrete(dir.path(), discrete_card, store.path(), true)
        .await
        .expect("a discrete host boots");
    discrete
        .deploy("m", source())
        .expect("a remote source is accepted on a discrete host");
    let _ = discrete.shutdown().await;
    let dir = safe_state_dir();
    let unified = support::try_boot_with_gpu(dir.path(), || None)
        .await
        .expect("a host without a GPU boots");
    unified
        .deploy("m", source())
        .expect("a remote source is accepted on a unified host");
    let _ = unified.shutdown().await;
}

/// ADR 0019 (upgrade of a generated policy), found live on the discrete-GPU
/// laptop host: 0.1.0-rc.4 recorded that machine as one `unified` domain, and
/// the upgraded standalone refused to start (`resource policy revision
/// conflict`). The generated policy is replaced once, with a notice; a
/// deployment whose stored document resolves on the new shape is re-sized for
/// it, one that states the old domain is named with what to do; the second
/// start is quiet.
// T26 T13
#[tokio::test]
async fn an_upgraded_standalone_migrates_its_generated_policy_to_the_discrete_shape() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let ports = support::engine_ports();
    // The first release saw no discrete card: one `unified` domain.
    let app = support::try_boot_discrete_on(dir.path(), || None, store.path(), ports)
        .await
        .expect("the unified boot");
    let name = app.host_document()["name"].as_str().unwrap().to_owned();
    assert_eq!(
        app.store
            .resource_policy(&name)
            .unwrap()
            .unwrap()
            .context
            .domain_ids
            .into_iter()
            .collect::<Vec<_>>(),
        ["unified"]
    );
    let templated = app
        .deploy("templated", ModelSource::Local { path: "m".into() })
        .expect("the unified template deploys");
    let minimal = serde_json::json!({"name": "minimal", "engine": "local", "model": "m"});
    let minimal = app
        .controller
        .create_configuration(
            "standalone",
            "minimal",
            &serde_json::json!({ "config": minimal }).to_string(),
            &app.host_document(),
        )
        .expect("a minimal document deploys")
        .deployment_id;
    // Re-review: a revision accepted before documents were kept has none.
    let sourceless = app
        .deploy("sourceless", ModelSource::Local { path: "m".into() })
        .unwrap();
    let _ = app.shutdown().await;
    // (The test crate has no SQLite binding; Python's does the one edit.)
    let removed = std::process::Command::new("python3")
        .args([
            "-c",
            "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); \
             c.execute('DELETE FROM managed_configuration_sources WHERE deployment_id=?', \
             (sys.argv[2],)); c.commit()",
        ])
        .arg(dir.path().join("server/srv.sqlite3"))
        .arg(&sourceless)
        .status()
        .unwrap();
    assert!(removed.success());

    let app = support::try_boot_discrete_on(dir.path(), discrete_card, store.path(), ports)
        .await
        .expect("the upgraded discrete boot migrates instead of refusing");
    let policy = app.store.resource_policy(&name).unwrap().unwrap();
    assert_eq!(
        policy.context.domain_ids.iter().collect::<Vec<_>>(),
        ["gpu0", "system"]
    );
    assert_eq!(policy.revision, 2);
    let notices = app.config_notices().join("\n");
    assert!(
        notices.contains("resource policy keystone generated for it was replaced"),
        "{notices}"
    );
    assert!(
        notices.contains("[unified] are now [gpu0, system]"),
        "{notices}"
    );
    assert!(
        notices.contains("re-sized for this machine's resource policy: minimal"),
        "{notices}"
    );
    assert!(notices.contains("keystone deploy --file"), "{notices}");
    assert!(notices.contains("templated"), "{notices}");
    assert!(
        notices.contains("no stored document to re-size them from")
            && notices.contains("sourceless"),
        "{notices}"
    );
    let effective = app
        .store
        .effective_configuration(&minimal)
        .unwrap()
        .unwrap()
        .effective;
    assert_eq!(
        effective["resources"]["ready"]["allocations"][0]["domain"], "gpu0",
        "{effective}"
    );
    assert_eq!(app.store.current_revision(&templated).unwrap(), Some(1));
    let _ = app.shutdown().await;

    let app = support::try_boot_discrete_on(dir.path(), discrete_card, store.path(), ports)
        .await
        .expect("the next start");
    let notices = app.config_notices().join("\n");
    assert!(
        !notices.contains("was replaced"),
        "one-time notice: {notices}"
    );
    assert_eq!(
        app.store.resource_policy(&name).unwrap().unwrap().revision,
        2
    );
    let _ = app.shutdown().await;
}

/// ADR 0019, SPEC §7, §13.2: an engine left Ready under the previous
/// generated policy holds memory the new shape cannot account for. The
/// upgraded start stops it with the ordinary Stop (verified cleanup releases
/// its charge) before it replaces the policy; nothing is released on the
/// observation alone.
// T26 T13 T33
#[tokio::test]
async fn an_engine_charged_under_the_previous_policy_is_stopped_before_the_migration() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let ports = support::engine_ports();
    let app = support::try_boot_discrete_on(dir.path(), || None, store.path(), ports)
        .await
        .expect("the unified boot");
    let id = app
        .deploy("held", ModelSource::Local { path: "m".into() })
        .unwrap();
    let op = app
        .controller
        .request_transition(&id, keystone_domain::LifecycleAction::Start)
        .await
        .unwrap();
    assert_eq!(
        app.controller.wait_terminal(&op).await.unwrap(),
        keystone_domain::LifecycleState::Ready
    );
    assert_eq!(app.store.resource_snapshot().unwrap().owners.len(), 1);
    let _ = app.shutdown().await;

    let app = support::try_boot_discrete_on(dir.path(), discrete_card, store.path(), ports)
        .await
        .expect("the upgraded boot stops the engine, then migrates");
    let notices = app.config_notices().join("\n");
    assert!(
        notices.contains("stopped with verified cleanup first: held"),
        "{notices}"
    );
    assert!(
        app.store.resource_snapshot().unwrap().owners.is_empty(),
        "released by the Stop's verified cleanup"
    );
    let name = app.host_document()["name"].as_str().unwrap().to_owned();
    assert_eq!(
        app.store
            .resource_policy(&name)
            .unwrap()
            .unwrap()
            .context
            .domain_ids
            .iter()
            .collect::<Vec<_>>(),
        ["gpu0", "system"]
    );
    let _ = app.shutdown().await;
}

/// ADR 0019 (final review I3): the device domain is charged the request plus
/// the engine's CUDA context and graphs. A card too small for any vLLM
/// template no longer fails the whole start (it did below about 4 GiB, from
/// a sized probe at boot); the host boots and each deployment is refused
/// with `insufficient_device_memory` and its numbers.
// T26
#[tokio::test]
async fn a_card_too_small_for_vllm_boots_and_refuses_the_deployment() {
    use keystone_agent::gpu_memory::{GpuDevice, GpuMemory, GpuSample};
    let small = || {
        Some(GpuSample {
            devices: vec![GpuDevice {
                index: 0,
                uuid: "GPU-00000000-2222-3333-4444-555555555555".into(),
                pci_bus_id: "00000000:01:00.0".into(),
                name: "small".into(),
                memory: Some(GpuMemory {
                    total_bytes: 3 << 30,
                    used_bytes: 0,
                    free_bytes: 3 << 30,
                }),
            }],
            sampled_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64,
        })
    };
    let dir = safe_state_dir();
    let store = store_with_checkpoint(1 << 30);
    let app = support::try_boot_discrete(dir.path(), small, store.path(), true)
        .await
        .expect("a small card boots");
    let error = app
        .deploy("m", ModelSource::Local { path: "m".into() })
        .expect_err("vLLM cannot fit a 3 GiB card");
    let structured = keystone_cli::output::StructuredError::from(error);
    assert_eq!(structured.code, "insufficient_device_memory");
    let _ = app.shutdown().await;
}

/// T15 (final review M12): the on-demand activation key names the
/// deployment's latest operation (so a request after a failed launch is a
/// new command). Once the first arrival's activation exists, that latest
/// operation changes, so a second arrival derives another key; it must still
/// join the activation in flight rather than start a second one.
// T15
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn arrivals_during_one_activation_join_it() {
    let dir = safe_state_dir();
    let app = boot(dir.path()).await;
    let id = app
        .deploy(
            "joined",
            ModelSource::Local {
                path: "/models/joined".into(),
            },
        )
        .unwrap();
    let controller = app.controller.clone();
    let requests: Vec<_> = (0..4)
        .map(|_| {
            let controller = controller.clone();
            let id = id.clone();
            tokio::spawn(async move { controller.activate_for_request(&id).await })
        })
        .collect();
    for request in requests {
        request.await.unwrap().expect("every arrival is served");
    }
    let starts = app.store.operations_of_kind(&id, "initialize").unwrap();
    assert_eq!(
        starts.len(),
        1,
        "one activation for every arrival: {starts:?}"
    );
    let _ = app.shutdown().await;
}

/// T10 T14 (final review M11, found live on the discrete-GPU laptop host): a
/// request for a deployment whose checkpoint is still being measured (its
/// revision is provisional until the digest sizes it, ADR 0014 §7) was
/// answered 429 "no room could be made ... after 3 switch rounds". It is
/// starting: the answer is retryable and says so.
// T10 T14
#[tokio::test]
async fn a_request_while_the_checkpoint_is_measured_is_told_it_is_starting() {
    let dir = safe_state_dir();
    let app = boot(dir.path()).await;
    let minimal =
        serde_json::json!({"name": "measured", "engine": "local", "model": "/models/measured"});
    let id = app
        .controller
        .create_configuration(
            "standalone",
            "measured",
            &serde_json::json!({ "config": minimal }).to_string(),
            &app.host_document(),
        )
        .expect("a minimal document deploys")
        .deployment_id;
    let revision = app.store.current_revision(&id).unwrap().unwrap();
    assert!(
        app.store
            .checkpoint_digest(&id, revision)
            .unwrap()
            .unwrap()
            .provisional,
        "sized once measured"
    );
    let refused = app
        .controller
        .activate_for_request(&id)
        .await
        .expect_err("not startable until measured");
    match refused {
        keystone_controller::LifecycleFault::Unavailable(message) => {
            assert!(message.contains("is starting"), "{message}");
            assert!(message.contains("being measured"), "{message}");
        }
        other => panic!("a retryable starting answer, not {other:?}"),
    }
    let _ = app.shutdown().await;
}

/// SPEC §15.2 (existing identity mismatched: fail for recovery): a standalone
/// host is published under the machine's hostname, and its state belongs to
/// that name. Fresh state proceeds under any hostname, the same hostname
/// proceeds, and another hostname (a new container's) is refused
/// `host_name_changed`, exit 2, naming both names and the fix. Tagged T06:
/// the host keeps one stable identity across restarts, and a changed name
/// never silently becomes a new host.
// T06
#[tokio::test]
async fn a_changed_hostname_on_existing_state_is_refused_with_both_names_and_the_fix() {
    use keystone_cli::output::{ExitCode, StructuredError};
    use keystone_cli::roles::{check_host_name, StartError};
    let fresh = keystone_store::Store::open_in_memory().unwrap();
    check_host_name(&fresh, Some("any-host")).expect("fresh state proceeds");

    let dir = safe_state_dir();
    let app = boot(dir.path()).await;
    let stored = app
        .store
        .embedded_host_name()
        .unwrap()
        .expect("a booted standalone records the name it published");
    check_host_name(&app.store, Some(stored.as_str())).expect("the same hostname proceeds");
    // No device inventory: the fixed `standalone` name, not a hostname.
    check_host_name(&app.store, None).expect("a name not taken from the hostname");

    let current = format!("{stored}-recreated");
    let error = check_host_name(&app.store, Some(current.as_str())).unwrap_err();
    assert!(
        matches!(&error, StartError::HostNameChanged { .. }),
        "{error:?}"
    );
    let refused = StructuredError::from(error);
    assert_eq!(refused.code, keystone_cli::output::HOST_NAME_CHANGED);
    assert_eq!(refused.closed_code(), "host_name_changed");
    assert_eq!(refused.exit_code(), ExitCode::INVALID_CONFIG);
    assert!(
        !refused.message.contains('\n'),
        "one line: {}",
        refused.message
    );
    for named in [
        format!("`{stored}`"),
        format!("`{current}`"),
        format!("docker run --hostname {stored}"),
    ] {
        assert!(
            refused.message.contains(&named),
            "{named}: {}",
            refused.message
        );
    }
    let _ = app.shutdown().await;
}

/// T52 — SPEC §§7.2, 8.2; ADR 0014 A25. Standalone is a server plus one
/// host: a fixed share is sized from the observed 121GiB pool, not its 70%
/// default managed-plus-reserve budget. Fake engines are CPU evidence only.
#[tokio::test]
async fn fixed_share_unified_standalone_preserves_observed_capacity_for_both_engines() {
    const PINNED: &str = "129922760704:129922760704";
    let variable = keystone_agent::memory::TEST_PINNED_HOST_MEMORY_ENV;
    if std::env::var(variable).ok().as_deref() != Some(PINNED) {
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "fixed_share_unified_standalone_preserves_observed_capacity_for_both_engines",
                    "--nocapture",
                ])
                .env(variable, PINNED)
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    for engine in [Engine::Sglang, Engine::Vllm] {
        let dir = safe_state_dir();
        let app = keystone_cli::roles::start_standalone_with_gpu(
            dir.path(),
            Arc::new(Provider(engine, support::engine_ports())),
            keystone_cli::host_observation::fixed_memory(121 << 30, 121 << 30),
            Arc::new(|| {
                Some(keystone_agent::gpu_memory::GpuSample {
                    devices: vec![keystone_agent::gpu_memory::GpuDevice {
                        index: 0,
                        uuid: "GPU-00000000-2222-3333-4444-555555555555".into(),
                        pci_bus_id: "0000000F:01:00.0".into(),
                        name: "GB10".into(),
                        memory: None,
                    }],
                    sampled_at_ms: keystone_protocol::now_unix_ms(),
                })
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            app.gpu_shape,
            keystone_agent::gpu_memory::HostShape::Unified
        );
        let deployment = serde_json::json!({
            "name": "fixed", "engine": "local", "model": "/models/fixed",
            "residency": "restart_only",
            "engine_config": {"context_length": 4096, "memory": {"share": 0.4}}
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = app.management_router();
        let server =
            tokio::spawn(async move { support::serve_management(listener, router).await.unwrap() });
        let credentials = std::fs::read_to_string(dir.path().join("identity/credentials")).unwrap();
        let admin = credentials
            .lines()
            .find_map(|line| line.strip_prefix("admin_token: "))
            .unwrap();
        let response = reqwest::Client::new()
            .post(format!("http://{address}/management/v1/deployments"))
            .bearer_auth(admin)
            .header("idempotency-key", ulid::Ulid::new().to_string())
            .json(&serde_json::json!({"config": deployment, "activate": false}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let receipt: serde_json::Value = response.json().await.unwrap();
        assert_eq!(status, reqwest::StatusCode::ACCEPTED, "{receipt}");
        let deployment_id = receipt["deployment_id"].as_str().unwrap();
        let effective = app
            .store
            .effective_configuration(deployment_id)
            .unwrap()
            .unwrap()
            .effective;
        assert_eq!(
            effective["engine_config"]["memory"]["share"]["total_bytes"],
            serde_json::json!(121i64 << 30),
            "{engine:?}: {effective}"
        );
        app.controller
            .activate_for_request(deployment_id)
            .await
            .expect("the admitted fixed share reaches the Fake engine");
        server.abort();
        let _ = app.shutdown().await;
    }
}

struct Provider(Engine, (u16, u16));
impl EngineProvider for Provider {
    fn installation(
        &self,
    ) -> Result<keystone_controller::EngineInstallation, keystone_controller::ProviderError> {
        let mut installation = keystone_testkit::fake_installation();
        installation.engine = self.0;
        installation.engine_ports = self.1;
        Ok(installation)
    }

    fn bindings_for_host(
        &self,
        clock: keystone_controller::coordinator::ServiceClock,
        log_dir: std::path::PathBuf,
        runtime_dir: std::path::PathBuf,
        totals: std::collections::BTreeMap<u32, i64>,
        memory: keystone_cli::host_observation::MemoryReader,
        placement_inventory: Option<keystone_config::effective::HostPolicy>,
    ) -> Arc<dyn keystone_controller::coordinator::EngineBindings> {
        assert!(
            totals.is_empty(),
            "an integrated GPU has no device memory counter"
        );
        Arc::new(Bindings {
            profile: keystone_controller::ProfileBindings::new(
                log_dir.clone(),
                runtime_dir.clone(),
            )
            .with_device_totals(totals)
            .with_memory_reader(memory)
            .with_placement_inventory(placement_inventory),
            fake: keystone_testkit::fake_bindings(clock, log_dir, runtime_dir),
        })
    }

    fn tools_factory(&self) -> keystone_controller::coordinator::ToolsFactory {
        keystone_testkit::fake_tools_factory()
    }
}

struct Bindings {
    profile: keystone_controller::ProfileBindings,
    fake: Arc<dyn keystone_controller::coordinator::EngineBindings>,
}
impl keystone_controller::coordinator::EngineBindings for Bindings {
    fn spec(
        &self,
        work: &keystone_store::ordinary_lifecycle::worker::InitializeWork,
    ) -> Result<
        keystone_adapters::resolve::AdapterSpec,
        keystone_controller::coordinator::CoordinatorError,
    > {
        // T52: build the production spec with the role's actual counters,
        // not the synthetic cards the default Fake binding supplies.
        self.profile.spec(work)
    }

    fn adapter(
        &self,
        engine: Engine,
        spec: keystone_adapters::resolve::AdapterSpec,
        tools: Arc<dyn keystone_adapters::traits::OwnedProcessLaunch>,
    ) -> Result<
        Arc<dyn keystone_adapters::traits::EngineAdapter>,
        keystone_controller::coordinator::CoordinatorError,
    > {
        self.fake.adapter(engine, spec, tools)
    }
}

/// T52 — SPEC §§7.2, 8.2; ADR 0014 A25. A reboot re-resolves the
/// persisted fixed-share source as a new stopped configuration, never mutates
/// the old revision's launch identity. Fake engines provide CPU evidence only.
#[tokio::test]
async fn fixed_share_reboot_rebases_stopped_accepted_configuration() {
    const CHILD: &str = "KEYSTONE_TEST_SHARE_REBOOT_PHASE";
    if let Ok(phase) = std::env::var(CHILD) {
        let state = std::path::PathBuf::from(std::env::var("KEYSTONE_TEST_SHARE_STATE").unwrap());
        let total: i64 = std::env::var("KEYSTONE_TEST_SHARE_TOTAL")
            .unwrap()
            .parse()
            .unwrap();
        let port: u16 = std::env::var("KEYSTONE_TEST_SHARE_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let app = keystone_cli::roles::start_standalone_with_gpu(
            &state,
            Arc::new(Provider(Engine::Sglang, (port, port + 1))),
            keystone_cli::host_observation::fixed_memory(total, total),
            Arc::new(|| None),
        )
        .await
        .unwrap();
        let record = state.join("accepted-test-configuration.json");
        if phase == "accept" {
            let mut deployment = serde_json::json!({
                "name": "fixed", "engine": "local", "model": "/models/fixed",
                "residency": "restart_only",
                "instances": 1, "placement": {"strategy": "spread"},
                "engine_config": {"context_length": 4096, "memory": {"share": 0.4}}
            });
            if std::env::var("KEYSTONE_TEST_SHARE_STARTUP").unwrap() == "declared" {
                deployment["engine_config"]["memory"]["startup"] = serde_json::json!("52GiB");
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let router = app.management_router();
            let server =
                tokio::spawn(
                    async move { support::serve_management(listener, router).await.unwrap() },
                );
            let credentials = std::fs::read_to_string(state.join("identity/credentials")).unwrap();
            let admin = credentials
                .lines()
                .find_map(|line| line.strip_prefix("admin_token: "))
                .unwrap();
            let response = reqwest::Client::new()
                .post(format!("http://{address}/management/v1/deployments"))
                .bearer_auth(admin)
                .header("idempotency-key", ulid::Ulid::new().to_string())
                .json(&serde_json::json!({"config": deployment, "activate": false}))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let receipt: serde_json::Value = response.json().await.unwrap();
            assert_eq!(status, reqwest::StatusCode::ACCEPTED, "{receipt}");
            let id = receipt["deployment_id"].as_str().unwrap();
            let effective = app.store.effective_configuration(id).unwrap().unwrap();
            let instances = app
                .store
                .revision_instances(id, effective.revision)
                .unwrap()
                .unwrap();
            assert_eq!(
                effective.effective["engine_config"]["memory"]["share"]["total_bytes"],
                total
            );
            let fingerprint = app
                .store
                .snapshot()
                .unwrap()
                .deployments
                .into_iter()
                .find(|entry| entry.id == id)
                .unwrap()
                .effective_fingerprint;
            std::fs::write(
                &record,
                serde_json::to_vec(&serde_json::json!({
                    "id": id, "revision": effective.revision, "effective": effective.effective,
                    "source": app.store.deployment_source(id).unwrap().unwrap().2,
                    "fingerprint": fingerprint,
                    "instances": instances,
                }))
                .unwrap(),
            )
            .unwrap();
            app.controller.activate_for_request(id).await.unwrap();
            let stop = app.controller.idle_stop(id).await.unwrap();
            app.controller.wait_terminal(&stop).await.unwrap();
            server.abort();
        } else {
            let previous: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
            let id = previous["id"].as_str().unwrap();
            let effective = app.store.effective_configuration(id).unwrap().unwrap();
            assert_eq!(
                effective.effective["engine_config"]["memory"]["share"]["total_bytes"],
                total
            );
            let fingerprint = app
                .store
                .snapshot()
                .unwrap()
                .deployments
                .into_iter()
                .find(|entry| entry.id == id)
                .unwrap()
                .effective_fingerprint;
            assert_eq!(
                app.store.deployment_source(id).unwrap().unwrap().2,
                previous["source"]
            );
            assert_eq!(
                serde_json::to_value(
                    app.store
                        .revision_instances(id, effective.revision)
                        .unwrap()
                        .unwrap()
                )
                .unwrap(),
                previous["instances"]
            );
            if phase == "same" {
                assert_eq!(serde_json::json!(effective.revision), previous["revision"]);
                assert_eq!(effective.effective, previous["effective"]);
                assert_eq!(serde_json::json!(fingerprint), previous["fingerprint"]);
            } else {
                assert_eq!(
                    effective.revision,
                    previous["revision"].as_i64().unwrap() + 1
                );
                assert_ne!(serde_json::json!(fingerprint), previous["fingerprint"]);
                let cold = &effective.effective["resources"]["cold"];
                assert!(!cold.is_null(), "a cold-start charge must be materialized");
                if std::env::var("KEYSTONE_TEST_SHARE_STARTUP").unwrap() == "declared" {
                    assert_eq!(cold, &previous["effective"]["resources"]["cold"]);
                } else {
                    assert_ne!(cold, &previous["effective"]["resources"]["cold"]);
                }
                let events = app.store.events_after(None, 1000).unwrap().events;
                let event = events
                    .iter()
                    .rev()
                    .find(|event| event.kind == "managed_configuration_accepted")
                    .unwrap();
                let payload: serde_json::Value = serde_json::from_str(&event.payload_json).unwrap();
                assert_eq!(
                    payload["memory_share_total_change"],
                    serde_json::json!({
                        "previous_total_bytes": previous["effective"]["engine_config"]["memory"]["share"]["total_bytes"],
                        "total_bytes": total
                    })
                );
            }
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match app.controller.activate_for_request(id).await {
                    Ok(_) => break,
                    Err(_) if tokio::time::Instant::now() < deadline => {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    Err(error) => panic!("restart activation failed: {error}"),
                }
            }
            let stop = app.controller.idle_stop(id).await.unwrap();
            app.controller.wait_terminal(&stop).await.unwrap();
        }
        app.shutdown().await.unwrap();
        return;
    }
    for (old, new) in [
        (130_663_170_048i64, 130_662_936_576i64),
        (130_662_936_576, 130_663_170_048),
    ] {
        for startup in ["derived", "declared"] {
            let state = safe_state_dir();
            let ports = support::engine_ports();
            let mut identity = None;
            for (phase, total) in [("accept", old), ("same", old), ("changed", new)] {
                let mut command = std::process::Command::new(std::env::current_exe().unwrap());
                support::isolate(&mut command);
                command
                    .args([
                        "--exact",
                        "fixed_share_reboot_rebases_stopped_accepted_configuration",
                        "--nocapture",
                    ])
                    .env(CHILD, phase)
                    .env("KEYSTONE_TEST_SHARE_STATE", state.path())
                    .env("KEYSTONE_TEST_SHARE_TOTAL", total.to_string())
                    .env("KEYSTONE_TEST_SHARE_PORT", ports.0.to_string())
                    .env("KEYSTONE_TEST_SHARE_STARTUP", startup)
                    .env(
                        keystone_agent::memory::TEST_PINNED_HOST_MEMORY_ENV,
                        format!("{total}:{total}"),
                    )
                    .env(keystone_agent::gpu_memory::TEST_PINNED_GPU_ENV, "");
                let output = tokio::task::spawn_blocking(move || command.output().unwrap())
                    .await
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{old} -> {new}, {startup}, {phase}:\n{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                let current_identity = (
                    std::fs::read(state.path().join("identity/credentials")).unwrap(),
                    std::fs::read(state.path().join("config/standalone.yaml")).unwrap(),
                );
                if let Some(previous) = &identity {
                    assert_eq!(previous, &current_identity);
                } else {
                    identity = Some(current_identity);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Issue 384: a GPU reading that never came is not a machine without a GPU.
// ---------------------------------------------------------------------------

use keystone_agent::gpu_memory::{BootClock, BootRetry, GpuObserver, ManualClock};
use keystone_cli::output::{ExitCode, StructuredError};
use keystone_cli::roles::StartError;

/// What one boot reading of the GPUs finds.
#[derive(Clone, Copy)]
enum Reading {
    /// `nvidia-smi` ran and did not answer.
    Failed,
    /// An `nvidia-smi` exists and this user cannot run it.
    NotRunnable,
    /// No `nvidia-smi` was found.
    Absent,
    /// A discrete 16 GB card.
    Card,
    /// An integrated GPU sharing host memory.
    Unified,
}

/// An observer that answers `script` in order, then repeats its last answer,
/// and the count of its calls. Every sample is taken now, as a real one is.
fn readings(script: &'static [Reading]) -> (Arc<GpuObserver>, Arc<std::sync::atomic::AtomicUsize>) {
    use keystone_agent::gpu_memory::{GpuDevice, GpuObservation, GpuSample};
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    let observer = Arc::new(move || {
        let call = counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match script[call.min(script.len() - 1)] {
            Reading::Failed => GpuObservation::Failed,
            Reading::NotRunnable => GpuObservation::NotRunnable,
            Reading::Absent => GpuObservation::NoNvidia,
            Reading::Card => GpuObservation::Sample(discrete_card().unwrap()),
            Reading::Unified => GpuObservation::Sample(GpuSample {
                devices: vec![GpuDevice {
                    index: 0,
                    uuid: "GPU-00000000-2222-3333-4444-555555555555".into(),
                    pci_bus_id: "0000000F:01:00.0".into(),
                    name: "GB10".into(),
                    memory: None,
                }],
                sampled_at_ms: keystone_protocol::now_unix_ms(),
            }),
        }
    });
    (observer, calls)
}

/// A clock that only the boot's own sleeps move, so no test waits and none
/// depends on the scheduler.
fn clock() -> Arc<dyn BootClock> {
    Arc::new(ManualClock::default())
}

static PORTS: std::sync::OnceLock<(u16, u16)> = std::sync::OnceLock::new();

async fn boot_observed(
    dir: &std::path::Path,
    script: &'static [Reading],
    models: &std::path::Path,
) -> (
    Result<keystone_cli::roles::App, StartError>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    boot_observed_with(dir, script, models, discrete_card).await
}

/// As [`boot_observed`], with `live` as the sampler of every reading after the
/// boot's: the observations that justify the policy, which are never taken
/// from the boot sample.
async fn boot_observed_with(
    dir: &std::path::Path,
    script: &'static [Reading],
    models: &std::path::Path,
    live: impl Fn() -> Option<keystone_agent::gpu_memory::GpuSample> + Send + Sync + 'static,
) -> (
    Result<keystone_cli::roles::App, StartError>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let (observe, calls) = readings(script);
    let started = support::try_boot_observed(
        dir,
        observe,
        BootRetry::BOOT,
        clock(),
        live,
        models,
        // The engine port range is part of the generated policy: one range for
        // every start of a test binary, as one machine has.
        *PORTS.get_or_init(support::engine_ports),
    )
    .await;
    (started, calls)
}

fn domains_of(app: &keystone_cli::roles::App, name: &str) -> Vec<String> {
    app.store
        .resource_policy(name)
        .unwrap()
        .unwrap()
        .context
        .domain_ids
        .into_iter()
        .collect()
}

fn policy_revision(app: &keystone_cli::roles::App, name: &str) -> i64 {
    app.store.resource_policy(name).unwrap().unwrap().revision
}

/// Boot a discrete state once and leave it stopped: a stored policy with
/// device domains and one deployment. Returns the host name, the deployment
/// and its revision.
async fn stored_discrete(
    dir: &std::path::Path,
    models: &std::path::Path,
) -> (String, String, Option<i64>) {
    let (started, _) = boot_observed(dir, &[Reading::Card], models).await;
    let app = started.expect("the discrete boot");
    let name = app.host_document()["name"].as_str().unwrap().to_owned();
    assert_eq!(domains_of(&app, &name), ["gpu0", "system"]);
    let id = app
        .deploy("m", ModelSource::Local { path: "m".into() })
        .unwrap();
    let revision = app.store.current_revision(&id).unwrap();
    let _ = app.shutdown().await;
    (name, id, revision)
}

/// The tree under `root`: every path with its kind, mode, size, modification
/// time and bytes. Read access times are not part of it.
fn snapshot(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, (u32, u64, i128, Vec<u8>)> {
    use std::os::unix::fs::MetadataExt;
    fn walk(
        dir: &std::path::Path,
        root: &std::path::Path,
        out: &mut std::collections::BTreeMap<std::path::PathBuf, (u32, u64, i128, Vec<u8>)>,
    ) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let bytes = if meta.is_file() {
                std::fs::read(&path).unwrap()
            } else {
                Vec::new()
            };
            out.insert(
                path.strip_prefix(root).unwrap().to_path_buf(),
                (
                    meta.mode(),
                    meta.len(),
                    i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
                    bytes,
                ),
            );
            if meta.is_dir() {
                walk(&path, root, out);
            }
        }
    }
    let mut out = Default::default();
    walk(root, root, &mut out);
    out
}

/// Issue 384, T26, SPEC §13.2 (uncertainty retains accounting): a start whose
/// state declares a card, and whose GPU reading never shows one, is refused
/// `device_unobserved` (exit 4) and changes nothing. A tool that fails is asked
/// again until the window is spent; a tool this user cannot run, and one that
/// is not found (a `PATH` that differs from the installation's looks the
/// same), are not waited for and are not read as the card going away. The
/// next start with an answering card finds the policy and every deployment as
/// they were, with no migration notice.
// T26 T13
#[tokio::test]
async fn an_unread_gpu_never_replaces_a_stored_discrete_policy() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let (name, id, revision) = stored_discrete(dir.path(), store.path()).await;

    for (script, waits) in [
        (&[Reading::Failed][..], true),
        (&[Reading::NotRunnable][..], false),
        (&[Reading::Absent][..], false),
    ] {
        let (started, calls) = boot_observed(dir.path(), script, store.path()).await;
        let error = started.err().expect("a start with no reading is refused");
        assert!(matches!(error, StartError::GpuUnobserved(_)), "{error:?}");
        let calls = calls.load(std::sync::atomic::Ordering::SeqCst);
        if waits {
            // One try a second inside a 30 s window.
            assert!((2..=31).contains(&calls), "{calls}");
        } else {
            assert_eq!(calls, 1, "waiting cannot change this reading");
        }
        let refused = StructuredError::from(error);
        assert_eq!(refused.code, "device_unobserved");
        assert_eq!(refused.exit_code(), ExitCode::INSUFFICIENT_RESOURCES);
        assert!(
            refused.message.contains("nvidia-smi"),
            "{}",
            refused.message
        );
        assert!(refused.message.contains("GPU memory domains"));
    }

    let (started, _) = boot_observed(dir.path(), &[Reading::Card], store.path()).await;
    let app = started.expect("the good start after the refused ones");
    let notices = app.config_notices().join("\n");
    assert!(!notices.contains("was replaced"), "{notices}");
    assert_eq!(domains_of(&app, &name), ["gpu0", "system"]);
    assert_eq!(policy_revision(&app, &name), 1);
    assert_eq!(app.store.current_revision(&id).unwrap(), revision);
    let _ = app.shutdown().await;
}

/// Issue 384: a refused start writes nothing but what the lock needs. The tree
/// of a prepared root holding a stored discrete policy, pending released and
/// installer migrations, retained installer staging and a generated configuration
/// that has to be written again is identical, byte for byte and in modification
/// time, after the refusal; the same start with a card then does the pending work.
// T26 T04
#[tokio::test]
async fn a_refused_gpu_start_leaves_a_prepared_state_tree_untouched() {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    stored_discrete(dir.path(), store.path()).await;
    let database = dir.path().join("server/srv.sqlite3");
    let connection = rusqlite::Connection::open(&database).unwrap();
    // Restore the released v65 shape, including owner constraints, before
    // removing the stamps for the released and installer migrations.
    connection
        .execute_batch(include_str!(
            "../../keystone-store/tests/fixtures/without-installer-v67.sql"
        ))
        .unwrap();
    connection
        .execute_batch(
            "DROP TABLE raw_host_publications;
             DELETE FROM schema_migrations WHERE version>=66;",
        )
        .unwrap();
    drop(connection);
    let engines = dir.path().join("engines");
    std::fs::remove_dir(&engines).unwrap();
    let staging = dir
        .path()
        .join("engine-install-service/uploads/interrupted-upload");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&staging)
        .unwrap();
    let staged_input = staging.join("input.part");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&staged_input)
        .unwrap()
        .write_all(b"retained installer input\n")
        .unwrap();
    let configuration = dir.path().join("config/standalone.yaml");
    std::fs::remove_file(&configuration).unwrap();

    let before = snapshot(dir.path());
    let (started, _) = boot_observed(dir.path(), &[Reading::Failed], store.path()).await;
    assert!(matches!(
        started.err().expect("refused"),
        StartError::GpuUnobserved(_)
    ));
    assert!(
        snapshot(dir.path()) == before,
        "a refused start changed the state tree"
    );
    assert!(!configuration.exists(), "no configuration was generated");
    assert!(!engines.exists(), "no engine directory was created");

    let (started, _) = boot_observed(dir.path(), &[Reading::Card], store.path()).await;
    let app = started.expect("the start with a card does the pending work");
    assert!(configuration.exists(), "the configuration is generated now");
    let _ = app.shutdown().await;
    assert!(engines.exists(), "the engine directory is created now");
    assert_eq!(
        std::fs::read(staged_input).unwrap(),
        b"retained installer input\n"
    );
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute_batch(
            "SELECT 1 FROM raw_host_publications;
             SELECT 1 FROM engine_install_charges;",
        )
        .expect("the pending released and installer migrations ran on this start");
    assert_eq!(
        connection
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        keystone_store::migrations::latest_version()
    );
}

/// Issue 384: where nothing requires a card, a reading that never came does not
/// block the role: a first start, and a start over a stored unified policy,
/// keep the CPU-capable behaviour (one `unified` domain) with a warning that
/// names the failed telemetry. Nothing is migrated or removed on the strength of
/// it, and only one try is made (nothing is waited for).
// T26
#[tokio::test]
async fn an_unread_gpu_does_not_block_a_state_that_requires_no_card() {
    use std::sync::atomic::Ordering;
    let store = store_with_checkpoint(2 << 30);
    for unread in [&[Reading::Failed][..], &[Reading::NotRunnable][..]] {
        // A first start.
        let dir = safe_state_dir();
        let (started, calls) = boot_observed(dir.path(), unread, store.path()).await;
        let app = started.expect("a first start with an unread GPU boots");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let name = app.host_document()["name"].as_str().unwrap().to_owned();
        assert_eq!(domains_of(&app, &name), ["unified"]);
        let notices = app.config_notices().join("\n");
        assert!(
            notices.contains("warning:") && notices.contains("could not be read"),
            "{notices}"
        );
        assert!(notices.contains("nvidia-smi"), "{notices}");
        let _ = app.shutdown().await;

        // A start over a stored unified policy, reached through a machine with
        // no `nvidia-smi` at all.
        let dir = safe_state_dir();
        let (started, _) = boot_observed(dir.path(), &[Reading::Absent], store.path()).await;
        let app = started.expect("the unified boot");
        assert!(
            app.config_notices().iter().all(|n| !n.contains("warning:")),
            "a machine with no nvidia-smi is not warned about"
        );
        let _ = app.shutdown().await;
        let (started, _) = boot_observed(dir.path(), unread, store.path()).await;
        let app = started.expect("a stored unified policy does not need a card");
        assert_eq!(domains_of(&app, &name), ["unified"]);
        assert_eq!(policy_revision(&app, &name), 1, "nothing was replaced");
        let notices = app.config_notices().join("\n");
        assert!(!notices.contains("was replaced"), "{notices}");
        assert!(notices.contains("could not be read"), "{notices}");
        let _ = app.shutdown().await;
    }
}

/// Issue 384: a card that answers on the third try is a normal start, where the
/// state requires one: the boot stops asking at the first answer and the
/// stored policy is untouched. A first start asks once.
// T26
#[tokio::test]
async fn a_card_that_answers_on_the_third_try_is_a_normal_start() {
    use std::sync::atomic::Ordering;
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let (name, _, _) = stored_discrete(dir.path(), store.path()).await;
    let (started, calls) = boot_observed(
        dir.path(),
        &[Reading::Failed, Reading::Failed, Reading::Card],
        store.path(),
    )
    .await;
    let app = started.expect("a card that answers within the window starts");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(matches!(
        app.gpu_shape,
        keystone_agent::gpu_memory::HostShape::Discrete(_)
    ));
    assert_eq!(policy_revision(&app, &name), 1);
    assert!(app.config_notices().iter().all(|n| !n.contains("replaced")));
    let _ = app.shutdown().await;

    // Nothing required a card here, so a first start does not wait for one.
    let fresh = safe_state_dir();
    let (started, calls) = boot_observed(
        fresh.path(),
        &[Reading::Failed, Reading::Card],
        store.path(),
    )
    .await;
    let app = started.expect("boots unified, with a warning");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let _ = app.shutdown().await;
}

/// Issue 384: no `nvidia-smi` at all, on a machine whose state requires no
/// card, boots at once on the `unified` domain, first start included, and
/// every later start keeps it.
// T26
#[tokio::test]
async fn a_machine_with_no_nvidia_smi_boots_unified_without_waiting() {
    use std::sync::atomic::Ordering;
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    for start in 0..2 {
        let (started, calls) = boot_observed(dir.path(), &[Reading::Absent], store.path()).await;
        let app = started.expect("a machine without nvidia-smi boots");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "nothing to wait for");
        assert_eq!(app.gpu_shape, keystone_agent::gpu_memory::HostShape::NoGpu);
        let name = app.host_document()["name"].as_str().unwrap().to_owned();
        assert_eq!(domains_of(&app, &name), ["unified"]);
        assert_eq!(policy_revision(&app, &name), 1, "start {start}");
        let _ = app.shutdown().await;
    }
}

/// Issue 384, ADR 0019: a real change of shape, confirmed by an answering
/// `nvidia-smi`, still migrates the generated policy, with its notice, even
/// after readings that failed; a unified machine stays unified.
// T26 T13
#[tokio::test]
async fn a_shape_change_confirmed_by_a_valid_reading_still_migrates() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let (name, _, _) = stored_discrete(dir.path(), store.path()).await;
    let (started, _) = boot_observed(
        dir.path(),
        &[Reading::Failed, Reading::Unified],
        store.path(),
    )
    .await;
    let app = started.expect("a valid reading after a failed one migrates");
    assert_eq!(
        app.gpu_shape,
        keystone_agent::gpu_memory::HostShape::Unified
    );
    assert_eq!(domains_of(&app, &name), ["unified"]);
    let notices = app.config_notices().join("\n");
    assert!(
        notices.contains("[gpu0, system] are now [unified]"),
        "{notices}"
    );
    assert_eq!(policy_revision(&app, &name), 2);
    let _ = app.shutdown().await;
}

/// Issue 384: the readings that justify the policy are taken when they are
/// needed, never from the boot sample (the generated policy accepts only a
/// reading of the last two seconds). A card that answered at start but gives no
/// reading when the role checks its policy is the same `device_unobserved`
/// refusal, naming the domains, not an invalid-observation error from the
/// store, and it comes before any policy write.
// T26 T13
#[tokio::test]
async fn a_card_that_answers_at_boot_but_not_when_the_policy_is_checked_is_refused() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let (name, _, _) = stored_discrete(dir.path(), store.path()).await;
    let (started, _) =
        boot_observed_with(dir.path(), &[Reading::Card], store.path(), || None).await;
    let error = started
        .err()
        .expect("no reading of the card when it counts");
    let StartError::GpuUnobserved(message) = &error else {
        panic!("{error:?}");
    };
    assert!(message.contains("gpu0"), "{message}");
    assert!(
        message.contains("did not replace the stored policy"),
        "{message}"
    );
    assert_eq!(StructuredError::from(error).code, "device_unobserved");

    // A start refused this late has spawned tasks that release the controller
    // lock a moment after it returns (the process exits at once in production).
    let mut next = boot_observed(dir.path(), &[Reading::Card], store.path())
        .await
        .0;
    for _ in 0..100 {
        if !matches!(next, Err(StartError::StateAlreadyOwned(_))) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        next = boot_observed(dir.path(), &[Reading::Card], store.path())
            .await
            .0;
    }
    let app = next.expect("the next start with a card that answers when asked");
    assert_eq!(policy_revision(&app, &name), 1);
    assert!(app.config_notices().iter().all(|n| !n.contains("replaced")));
    let _ = app.shutdown().await;
}

/// The revision of the embedded host's stored policy, read from the database
/// the running role holds (a read-only connection; WAL readers are not blocked).
/// `None` if it cannot be read after a few tries.
fn embedded_policy_revision(database: &std::path::Path) -> Option<i64> {
    for _ in 0..20 {
        let read = std::process::Command::new("python3")
            .args([
                "-c",
                "import sqlite3,sys; \
                 c=sqlite3.connect('file:'+sys.argv[1]+'?mode=ro',uri=True,timeout=30); \
                 r=c.execute('SELECT p.revision FROM host_resource_policies p \
                              JOIN host_resource_namespaces n ON n.policy_key=p.host_id \
                              WHERE n.kind=\\'embedded\\'').fetchone(); \
                 print(r[0] if r else '')",
            ])
            .arg(database)
            .output()
            .ok()?;
        if read.status.success() {
            return String::from_utf8_lossy(&read.stdout).trim().parse().ok();
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

/// Issue 384: a reading is judged by the age it has when the policy consumes
/// it, and is never renewed. A card that answers, but with a reading older than
/// the policy accepts (2 s in the generated policy), is `device_unobserved`
/// (exit 4), not an invalid-observation `internal` (exit 13) from the store.
// T26 T13
#[tokio::test]
async fn a_reading_older_than_the_policy_accepts_is_unobserved_not_internal() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let (name, _, _) = stored_discrete(dir.path(), store.path()).await;
    let stale = || {
        let mut sample = discrete_card().unwrap();
        sample.sampled_at_ms -= 10_000;
        Some(sample)
    };
    let (started, _) = boot_observed_with(dir.path(), &[Reading::Card], store.path(), stale).await;
    let error = started.err().expect("a stale reading is not evidence");
    let refused = StructuredError::from(error);
    assert_eq!(refused.code, "device_unobserved", "{}", refused.message);
    assert_eq!(refused.exit_code(), ExitCode::INSUFFICIENT_RESOURCES);
    assert!(
        refused.message.contains("older than"),
        "{}",
        refused.message
    );

    let mut next = boot_observed(dir.path(), &[Reading::Card], store.path())
        .await
        .0;
    for _ in 0..100 {
        if !matches!(next, Err(StartError::StateAlreadyOwned(_))) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        next = boot_observed(dir.path(), &[Reading::Card], store.path())
            .await
            .0;
    }
    let app = next.expect("the next start with a fresh reading");
    assert_eq!(policy_revision(&app, &name), 1);
    let _ = app.shutdown().await;
}

/// Issue 384: a refusal that comes at publication, after the migration of the
/// stored policy had committed, says so, from the migration's own outcome. The
/// first reading (the check before the migration) is good, the next (the
/// publication) is not: the policy was replaced by then, and the message and
/// the store agree. Pending installer removal and its exact deletion consent
/// survive the refusal; only a successful start may reconcile them.
// T26 T13 T58
#[tokio::test]
async fn a_refusal_at_publication_preserves_pending_removal_and_reports_migration() {
    use keystone_agent::engine_install::{service, Usage};
    use keystone_agent::host_admin::{RoleKind, Target};
    use rusqlite::OptionalExtension as _;
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    const CHILD: &str = "KEYSTONE_PUBLICATION_REMOVAL_CHILD";
    const TEST: &str = "a_refusal_at_publication_preserves_pending_removal_and_reports_migration";
    if std::env::var_os(CHILD).is_none() {
        // The real service reads role-owned environment settings. Isolate them
        // in a child instead of changing the parallel test runner's environment.
        let home = safe_state_dir();
        let tools = home.path().join("tools");
        std::fs::create_dir(&tools).unwrap();
        std::fs::set_permissions(&tools, std::fs::Permissions::from_mode(0o700)).unwrap();
        keystone_config::test_support::write_executable(
            &tools.join("git"),
            "#!/bin/sh\ncase \"$*\" in *--version*) printf 'git version 2.40.0\\n'; exit 0;; esac\nprintf 'fixture source preparation failed\\n'\nexit 23\n",
            0o700,
        )
        .unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        support::isolate(&mut child);
        let output = child
            .args(["--exact", TEST, "--nocapture"])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", home.path().join("data"))
            .env("KEYSTONE_INSTALL_TOOL_DIRECTORIES", tools)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    }

    async fn install_request(target: &Target, host: &str, request: Value) -> Value {
        service::execute_observed(
            target,
            host,
            request,
            Some(Usage::default()),
            Some(keystone_agent::engine_install::ResourceObservation {
                memory_total: 64 << 30,
                memory_available: 64 << 30,
                disk_available: 64 << 30,
            }),
            &keystone_config::install_settings::InstallSettings::from_process_env(),
        )
        .await
        .unwrap()
    }
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    // A stored unified policy: a card now shows, so the start migrates.
    let (started, _) = boot_observed(dir.path(), &[Reading::Absent], store.path()).await;
    let app = started.expect("the unified boot");
    let name = app.host_document()["name"].as_str().unwrap().to_owned();
    let target = Target {
        role_document: dir.path().join("config/standalone.yaml"),
        kind: RoleKind::Standalone,
        engines: keystone_cli::engine::role_engines(dir.path(), None, &|_| None).unwrap(),
        state_dir: dir.path().to_owned(),
        socket: dir.path().join(keystone_agent::control_socket::SOCKET_NAME),
    };
    // Produce genuine host consent for a failed, admitted installation. The
    // fixture Git fails before network access or a compiler is invoked.
    let bytes = serde_json::to_vec(&json!({
        "schema_version":1,"kind":"engine_install","engine":"tensorfold",
        "platform":{"os":std::env::consts::OS,"arch":std::env::consts::ARCH},
        "source":{"git":"https://fixture.invalid/repo.git","commit":"a".repeat(40)},
        "build":{
            "backend":"cmake","cmake":{"build_type":"Release"},
            "tools":[{"name":"cmake","version":"3.25.1"}],
            "limits":{
                "memory":"64MiB","swap":"0GiB","cpus":1,
                "timeout":"5s","disk":"16MiB","processes":32
            }
        }
    }))
    .unwrap();
    let spec_digest = format!("{:x}", Sha256::digest(&bytes));
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(&mut encoded, "{byte:02x}").unwrap();
    }
    install_request(
        &target,
        &name,
        json!({"action":"upload","digest":spec_digest,"offset":0,"hex":encoded,"complete":true}),
    )
    .await;
    let preview = install_request(
        &target,
        &name,
        json!({"action":"preview","spec_digest":spec_digest,"files":[]}),
    )
    .await;
    let operation = preview["operation_id"].as_str().unwrap().to_owned();
    let directory = std::path::PathBuf::from(preview["destination"].as_str().unwrap());
    install_request(
        &target,
        &name,
        json!({"action":"start","operation_id":operation,"digest":preview["digest"],"confirm_name":"tensorfold"}),
    )
    .await;
    let terminal = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let status = install_request(
                &target,
                &name,
                json!({"action":"status","operation_id":operation}),
            )
            .await;
            if status["state"] == "failed" {
                break status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(terminal["charged"], false);
    let removal = install_request(
        &target,
        &name,
        json!({"action":"uninstall_preview","operation_id":operation}),
    )
    .await;
    let removal_digest = removal["digest"].as_str().unwrap().to_owned();
    let consent = dir
        .path()
        .join("engine-install-service/previews")
        .join(&operation)
        .join("uninstall-preview.json");
    let before = Arc::new(std::fs::read(&consent).unwrap());
    let _ = app.shutdown().await;
    let database = dir.path().join("server/srv.sqlite3");
    let stored = keystone_store::Store::open(&database).unwrap();
    stored
        .claim_engine_uninstall(&name, &operation, &directory, &removal_digest)
        .unwrap();
    assert_eq!(
        stored
            .pending_engine_uninstall_digest(&name, &operation)
            .unwrap(),
        Some(removal_digest.clone())
    );
    drop(stored);

    // The fake follows the durable transition, whoever asks and however often:
    // a card while the embedded policy is at revision 1, nothing once revision
    // 2 has committed.
    let observation_database = database.clone();
    let observed_consent = consent.clone();
    let queued_consent = before.clone();
    let card_until_migrated = move || {
        if embedded_policy_revision(&observation_database) == Some(1) {
            return discrete_card();
        }
        // Give any incorrectly started reconciliation time to finish while
        // publication waits for this GPU reading. No resumed work is expected
        // on the fixed path, so that path spends at most this bounded window.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::fs::read(&observed_consent).unwrap() == *queued_consent
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        None
    };
    let (started, _) = boot_observed_with(
        dir.path(),
        &[Reading::Card],
        store.path(),
        card_until_migrated,
    )
    .await;
    let error = started.err().expect("the publication reading fails");
    let StartError::GpuUnobserved(message) = &error else {
        panic!("{error:?}");
    };
    assert!(
        message.contains("when the role published its policy"),
        "refused at publication, not at the first check: {message}"
    );
    assert!(
        message.contains("already replaced the generated policy"),
        "{message}"
    );
    assert_eq!(
        std::fs::read(&consent).unwrap().as_slice(),
        before.as_slice(),
        "a start refused at publication must not revoke queued deletion consent"
    );
    let read = rusqlite::Connection::open_with_flags(
        &database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let pending: Option<String> = read
        .query_row(
            "SELECT digest FROM engine_install_uninstall_claims
             WHERE host_id=?1 AND operation_id=?2 AND removed=0",
            rusqlite::params![name, operation],
            |row| row.get(0),
        )
        .optional()
        .unwrap();
    assert_eq!(pending.as_deref(), Some(removal_digest.as_str()));
    drop(read);
    let recovery_lock = nix::fcntl::Flock::lock(
        std::fs::File::open(consent.parent().unwrap().join(".start.lock")).unwrap(),
        nix::fcntl::FlockArg::LockExclusive,
    )
    .unwrap();

    // The store agrees: the migration had committed.
    let mut next = boot_observed(dir.path(), &[Reading::Card], store.path())
        .await
        .0;
    for _ in 0..100 {
        if !matches!(next, Err(StartError::StateAlreadyOwned(_))) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        next = boot_observed(dir.path(), &[Reading::Card], store.path())
            .await
            .0;
    }
    let mut app = next.expect("the next start");
    assert_eq!(domains_of(&app, &name), ["gpu0", "system"]);
    assert_eq!(policy_revision(&app, &name), 2);
    assert!(
        app.config_notices()
            .iter()
            .all(|n| !n.contains("was replaced")),
        "already current: no second migration"
    );
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let occupied_address = occupied.local_addr().unwrap();
    for (inference, management, listener) in [
        (
            occupied_address,
            "127.0.0.1:0".parse().unwrap(),
            "inference",
        ),
        (
            "127.0.0.1:0".parse().unwrap(),
            occupied_address,
            "management",
        ),
    ] {
        let error = app.bind_listeners(inference, management).await.unwrap_err();
        assert!(error.to_string().contains(listener), "{error}");
        assert!(error.to_string().contains("already in use"), "{error}");
    }
    drop(recovery_lock);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while std::fs::read(&consent).unwrap() == *before && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        std::fs::read(&consent).unwrap().as_slice(),
        before.as_slice(),
        "a listener bind refusal must not revoke queued deletion consent"
    );
    let recovery_lock = nix::fcntl::Flock::lock(
        std::fs::File::open(consent.parent().unwrap().join(".start.lock")).unwrap(),
        nix::fcntl::FlockArg::LockExclusive,
    )
    .unwrap();
    let (_inference, management) = app
        .bind_listeners(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
        .unwrap();
    let address = management.local_addr().unwrap();
    let router = app.management_router();
    let server =
        tokio::spawn(async move { support::serve_management(management, router).await.unwrap() });
    let credentials = std::fs::read_to_string(dir.path().join("identity/credentials")).unwrap();
    let admin = credentials
        .lines()
        .find_map(|line| line.strip_prefix("admin_token: "))
        .unwrap();
    let client = reqwest::Client::new();
    let base = format!("http://{address}/management/v1/hosts/standalone/engine-installs");
    let retry = || {
        client
            .post(format!("{base}/{operation}/uninstall"))
            .bearer_auth(admin)
            .json(&json!({"digest":removal_digest,"confirm_name":operation}))
            .send()
    };
    // The host's admission lock deterministically holds recovery. A retry
    // cannot overtake it, while ordinary listing remains available.
    let gated: Value = retry().await.unwrap().json().await.unwrap();
    assert_eq!(gated["error"]["code"], "installation_busy", "{gated}");
    let listed = client.get(&base).bearer_auth(admin).send().await.unwrap();
    assert!(listed.status().is_success());
    assert_eq!(
        std::fs::read(&consent).unwrap().as_slice(),
        before.as_slice()
    );
    assert!(directory.exists());
    // A held lock only delays this operation. Once its initial attempt is
    // handed to the watcher, an unrelated input upload must be admitted.
    let upload_digest = format!("{:x}", Sha256::digest([0_u8]));
    let uploaded = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let response = client
                .post(format!("{base}/inputs"))
                .bearer_auth(admin)
                .json(&json!({
                    "digest":upload_digest,"offset":0,"hex":"00","complete":true
                }))
                .send()
                .await
                .unwrap();
            if response.status() != reqwest::StatusCode::CONFLICT {
                break response;
            }
            let error: Value = response.json().await.unwrap();
            assert_eq!(error["error"]["code"], "installation_busy", "{error}");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a held installation lock must not gate unrelated mutations");
    assert!(uploaded.status().is_success(), "{}", uploaded.status());
    let still_gated: Value = retry().await.unwrap().json().await.unwrap();
    assert_eq!(
        still_gated["error"]["code"], "installation_busy",
        "{still_gated}"
    );
    assert_eq!(
        std::fs::read(&consent).unwrap().as_slice(),
        before.as_slice()
    );
    drop(recovery_lock);
    let read = rusqlite::Connection::open_with_flags(
        &database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while read
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM engine_install_uninstall_claims
                 WHERE host_id=?1 AND operation_id=?2 AND removed=0)",
                rusqlite::params![name, operation],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
        {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the successful start resumes the pending removal");
    let revoked: Value = serde_json::from_slice(&std::fs::read(consent).unwrap()).unwrap();
    assert_eq!(revoked["denied"], true);
    let stale = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let result: Value = retry().await.unwrap().json().await.unwrap();
            if result["error"]["code"] != "installation_busy" {
                break result;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(stale["error"]["code"], "confirmation_stale", "{stale}");
    assert!(
        directory.exists(),
        "the queued retry must not delete the installation"
    );
    server.abort();
    let _ = app.shutdown().await;
}

/// Issue 384: a GPU answer that takes 2 to 3 seconds does not age the host
/// memory observation. The start reads the GPU first and host memory last, so
/// both are inside the policy's 2 s freshness limit when they are consumed; read
/// in the other order, the memory reading would be older than the limit and the
/// store would reject the set (`internal`, exit 13).
// T26 T13
#[tokio::test]
async fn a_slow_gpu_answer_does_not_age_the_host_memory_observation() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let (name, _, _) = stored_discrete(dir.path(), store.path()).await;
    let slow_but_fresh = || {
        std::thread::sleep(std::time::Duration::from_millis(2300));
        discrete_card()
    };
    let (started, _) =
        boot_observed_with(dir.path(), &[Reading::Card], store.path(), slow_but_fresh).await;
    let app = started.expect("a slow but fresh GPU answer, with fresh host memory, starts");
    assert_eq!(policy_revision(&app, &name), 1);
    let _ = app.shutdown().await;
}

/// Issue 384: only the embedded host's stored policy is a requirement. A device
/// policy stored for another host does not block a role whose own policy is
/// unified.
// T26
#[tokio::test]
async fn another_hosts_stored_device_policy_is_not_this_roles_requirement() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let (started, _) = boot_observed(dir.path(), &[Reading::Absent], store.path()).await;
    started.expect("the unified boot").shutdown().await.ok();
    // (The test crate has no SQLite binding; Python's does the one edit.) A
    // policy row of another host, with a device domain, beside the embedded one.
    let added = std::process::Command::new("python3")
        .args([
            "-c",
            "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); \
             row=c.execute('SELECT revision,policy_json,host_id FROM host_resource_policies').fetchone(); \
             c.execute('INSERT INTO host_resource_policies(host_id,revision,policy_json) \
                        VALUES(?,?,?)', ('other-host', row[0], \
                        row[1].replace(row[2],'other-host').replace('\"memory\":\"unified\"','\"memory\":\"device\"'))); \
             c.execute('INSERT INTO host_resource_namespaces(host_id,policy_key,kind) \
                        VALUES(?,?,?)', ('other-host', 'other-host', 'remote')); \
             c.commit()",
        ])
        .arg(dir.path().join("server/srv.sqlite3"))
        .status()
        .unwrap();
    assert!(added.success());
    let (started, _) = boot_observed(dir.path(), &[Reading::Failed], store.path()).await;
    let app = started.expect("another host's policy requires nothing of this role");
    assert!(app
        .config_notices()
        .iter()
        .any(|n| n.contains("could not be read")));
    let _ = app.shutdown().await;
}

/// Issue 384, SPEC §13.2: the store's own compatibility decision comes first. A
/// store written by a newer keystone is refused `store_from_newer_version`
/// (exit 5, never restarted), not as a missing GPU (exit 4, restarted), even
/// with a recognisable device policy in it and a GPU that does not answer.
// T33 T26
#[tokio::test]
async fn a_newer_store_is_refused_as_such_before_a_gpu_is_considered() {
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    stored_discrete(dir.path(), store.path()).await;
    let stamped = std::process::Command::new("python3")
        .args([
            "-c",
            "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); \
             c.execute('INSERT INTO schema_migrations(version) VALUES(100000)'); c.commit()",
        ])
        .arg(dir.path().join("server/srv.sqlite3"))
        .status()
        .unwrap();
    assert!(stamped.success());
    let (started, _) = boot_observed(dir.path(), &[Reading::Failed], store.path()).await;
    let error = started.err().expect("a newer store is refused");
    let refused = StructuredError::from(error);
    assert_eq!(refused.code, "store_from_newer_version");
    assert_eq!(refused.exit_code(), ExitCode::UNSUPPORTED);
}

/// Issue 384: the same decision end to end through a real `nvidia-smi`
/// executable that fails twice, as a driver still loading does, then answers.
/// The role starts discrete over its stored policy and the fake was run three
/// times. The retry runs on a manual clock, so nothing here depends on how
/// quickly processes start.
// T26
#[tokio::test]
async fn a_nvidia_smi_that_fails_twice_then_answers_starts_discrete() {
    use std::os::unix::fs::PermissionsExt;
    let dir = safe_state_dir();
    let store = store_with_checkpoint(2 << 30);
    let (name, _, _) = stored_discrete(dir.path(), store.path()).await;

    let tools = safe_state_dir();
    let counter = tools.path().join("calls");
    let row =
        "0, GPU-00000000-2222-3333-4444-555555555555, 00000000:01:00.0, RTX, 16376, 1536, 14840";
    let script = tools.path().join("nvidia-smi");
    // Shell builtins only: the fake runs with a cleared environment. The
    // `--probe` run lets the test wait out `ETXTBSY` without counting a call.
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\nn=0\n[ -f '{c}' ] && read n < '{c}'\n\
             n=$((n+1))\necho $n > '{c}'\n[ $n -lt 3 ] && exit 9\necho '{row}'\n",
            c = counter.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..500 {
        match std::process::Command::new(&script).arg("--probe").status() {
            Err(error) if error.raw_os_error() == Some(26) => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            _ => break,
        }
    }
    let observe: Arc<GpuObserver> = Arc::new(move || {
        keystone_agent::gpu_memory::observe_program(&script, std::time::Duration::from_secs(60))
    });
    let app = support::try_boot_observed(
        dir.path(),
        observe,
        BootRetry::BOOT,
        clock(),
        discrete_card,
        store.path(),
        *PORTS.get_or_init(support::engine_ports),
    )
    .await
    .expect("a card that answers on the third run starts");
    assert_eq!(std::fs::read_to_string(&counter).unwrap().trim(), "3");
    assert!(matches!(
        app.gpu_shape,
        keystone_agent::gpu_memory::HostShape::Discrete(_)
    ));
    assert_eq!(policy_revision(&app, &name), 1);
    let _ = app.shutdown().await;
}
