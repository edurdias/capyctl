mod support;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use capyctl_config::effective::resolve_effective;
use capyctl_controller::OwnedCoordinatorState;
use capyctl_management::{
    configuration::SharedConfigurationSource, configuration_router, ManagementCredentials,
};
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
};
use tower::ServiceExt;

const MANAGEMENT: &str = "management-credential-012345678901234567890";
const INFERENCE: &str = "inference-credential-0123456789012345678901";

fn fixture() -> (
    tempfile::TempDir,
    Arc<Mutex<OwnedCoordinatorState>>,
    Value,
    Value,
) {
    // Production custody rejects the group-writable checkout and shared /tmp.
    let directory = tempfile::Builder::new()
        .prefix("capyctl-management-")
        .tempdir_in(std::env::var_os("HOME").unwrap())
        .unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = OwnedCoordinatorState::open(directory.path()).unwrap();
    let fixture: Value = serde_json::from_str(include_str!(
        "../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
    ))
    .unwrap();
    let config = fixture["input"]["deployment"].clone();
    let host = fixture["input"]["host"].clone();
    let effective = resolve_effective(&config, &host).unwrap();
    state
        .store()
        .import_resource_policy(
            state.session(),
            &effective.host,
            &[capyctl_domain::resources::MemoryObservation {
                domain: "unified".into(),
                capacity_bytes: 64_i64 << 30,
                available_bytes: 64_i64 << 30,
                sampled_at_ms: 1000,
                outside_processes: None,
            }],
            1000,
        )
        .unwrap();
    (directory, Arc::new(Mutex::new(state)), config, host)
}

fn app(state: Arc<Mutex<OwnedCoordinatorState>>, host: Value) -> axum::Router {
    support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::new(state, host, "owner").unwrap(),
        )),
    )
}
fn request(method: &str, path: &str, key: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {MANAGEMENT}"))
        .header("content-type", "application/json")
        .header("idempotency-key", key)
        .body(Body::from(body.to_string()))
        .unwrap()
}
async fn json_response(response: axum::response::Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap()
}

fn hold_out_profile(host: &mut Value, version: &str) {
    let profile = &mut host["runtime_profiles"]["local"];
    profile["engine"] = json!("tensorrt-llm");
    profile["executable"] = json!("/opt/tensorrt-llm/bin/trtllm-serve");
    profile["build_fingerprint"] = json!(version);
    profile["args"] = json!([]);
    profile["env"] = json!({});
    profile["security"]["deep_park"] = json!("disabled");
}
// T14 T26 / SPEC §7.2: placement without a budget fails before admission
// creates any source download or checkpoint measurement work.
#[tokio::test]
async fn llamacpp_cpu_offload_starts_no_checkpoint_hash_or_download() {
    use capyctl_controller::checkpoint_digests::{CheckpointDigests, DigestSource, MeasureFuture};
    struct NoCheckpointWork;
    impl DigestSource for NoCheckpointWork {
        fn reachable(&self, _: &str) -> bool {
            panic!("a refused deployment must never reach checkpoint work")
        }
        fn measure(&self, _: capyctl_store::checkpoint_digests::PendingDigest) -> MeasureFuture {
            panic!("a refused deployment must never start hashing")
        }
    }
    for remote in [false, true] {
        for location in ["typed", "deployment_args", "profile_args"] {
            let (directory, state, mut config, mut host) = fixture();
            let profile = &mut host["runtime_profiles"]["local"];
            profile["engine"] = json!("llamacpp");
            profile["executable"] = json!("/opt/llama.cpp/bin/llama-server");
            profile["build_fingerprint"] = json!("1.1.0+17152752");
            profile["args"] = json!([]);
            profile["security"]["deep_park"] = json!("disabled");
            config["residency"] = json!("restart_only");
            config["engine_config"] = json!({"context_length": 1024});
            config.as_object_mut().unwrap().remove("resources");
            let missing = directory.path().join("checkpoint-must-not-be-read");
            config["model"]["path"] = json!(missing);
            if remote {
                let model = config["model"].as_object_mut().unwrap();
                model.remove("path");
                model.insert(
                    "source".into(),
                    json!({"huggingface": {
                        "repo": "example/model",
                        "revision": "0123456789abcdef0123456789abcdef01234567"
                    }}),
                );
            }
            match location {
                "typed" => config["engine_config"]["llamacpp"] = json!({"n_gpu_layers": 0}),
                "deployment_args" => {
                    config["engine_config"]["accept_extra_args"] = json!(true);
                    config["engine_config"]["extra_args"] = json!(["--cpu-moe"]);
                }
                "profile_args" => profile["args"] = json!(["--cpu-moe"]),
                _ => unreachable!(),
            }
            let response = app(state.clone(), host)
                .oneshot(request(
                    "POST",
                    "/management/v1/deployments",
                    "split",
                    json!({"config": config, "activate": false}),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), 400, "{location}, remote={remote}");
            let body = json_response(response).await;
            assert_eq!(
                body["error"]["code"], "llamacpp_split_memory_unsupported",
                "{body}"
            );
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("llamacpp_split_memory_unsupported"),
                "{body}"
            );
            assert!(body["error"]["operation_id"].is_null(), "{body}");
            assert!(!missing.exists());
            {
                let owner = state.lock().unwrap();
                assert_eq!(owner.store().deployment_count().unwrap(), 0);
                assert!(owner
                    .store()
                    .pending_checkpoint_digests()
                    .unwrap()
                    .is_empty());
                assert!(owner.store().pending_model_sources().unwrap().is_empty());
                assert!(owner.store().resource_snapshot().unwrap().owners.is_empty());
            }
            // Exercise the actual supervisor entry point after rejection;
            // an empty durable queue is what prevents asynchronous hashing.
            let digests = CheckpointDigests::new(state, Arc::new(NoCheckpointWork));
            assert!(digests.pass().is_empty());
        }
    }
}

// Unified declared budgets keep the pre-existing create/replace contract,
// even when the checkpoint has not yet been hashed or materialized.
#[tokio::test]
async fn declared_llamacpp_placement_is_accepted_before_checkpoint_hashing() {
    for budget in ["resources", "request", "kv_cache"] {
        for profile_args in [false, true] {
            let (directory, state, mut config, mut host) = fixture();
            let profile = &mut host["runtime_profiles"]["local"];
            profile["engine"] = json!("llamacpp");
            profile["executable"] = json!("/opt/llama.cpp/bin/llama-server");
            profile["build_fingerprint"] = json!("1.1.0+17152752");
            profile["args"] = if profile_args {
                json!(["--cpu-moe"])
            } else {
                json!([])
            };
            profile["security"]["deep_park"] = json!("disabled");
            config["residency"] = json!("restart_only");
            config["engine_config"] = if profile_args {
                json!({})
            } else {
                json!({"llamacpp": {"n_gpu_layers": 0}})
            };
            config["engine_config"]["context_length"] = json!(1024);
            if budget != "resources" {
                config.as_object_mut().unwrap().remove("resources");
                config["engine_config"]["memory"] = match budget {
                    "request" => json!({"request": "16GiB"}),
                    "kv_cache" => json!({"kv_cache": "4GiB"}),
                    _ => unreachable!(),
                };
            }
            let missing = directory.path().join("not-yet-materialized");
            config["model"]["path"] = json!(missing);
            let router = app(state.clone(), host);
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    "/management/v1/deployments",
                    "declared",
                    json!({"config":config,"activate":false}),
                ))
                .await
                .unwrap();
            let status = response.status();
            let created = json_response(response).await;
            assert_eq!(
                status, 202,
                "{budget}, profile_args={profile_args}: {created}"
            );
            let id = created["deployment_id"].as_str().unwrap();
            config["routes"] = json!(["replacement"]);
            let response = router
                .oneshot(request(
                    "PUT",
                    &format!("/management/v1/deployments/{id}"),
                    "replace",
                    json!({"config":config,"expected_revision":1}),
                ))
                .await
                .unwrap();
            let status = response.status();
            let replaced = json_response(response).await;
            assert_eq!(
                status, 202,
                "{budget}, profile_args={profile_args}: {replaced}"
            );
            assert_eq!(replaced["revision"], "2", "{replaced}");
            assert!(!missing.exists());
            let owner = state.lock().unwrap();
            assert!(!owner
                .store()
                .pending_checkpoint_digests()
                .unwrap()
                .is_empty());
            assert!(owner.store().resource_snapshot().unwrap().owners.is_empty());
        }
    }
}

// A fixed placement argument on one host cannot hide a usable host that
// publishes the same profile name with a different engine family.
#[tokio::test]
async fn mixed_profile_check_skips_only_the_no_budget_llama_candidate() {
    let (_directory, state, _, _) = fixture();
    let blocked = publish_host(&state, "host-llama", 'e', json!({}));
    let available = publish_host(&state, "host-vllm", 'f', json!({}));
    {
        let owner = state.lock().unwrap();
        for id in [&blocked, &available] {
            owner
                .store()
                .record_host_version(
                    id,
                    &capyctl_store::host_versions::HostVersion {
                        binary_version: "0.2.0".into(),
                        compatibility: "supported".into(),
                        reason: String::new(),
                        capabilities: vec!["heartbeats".into(), "engine_groups".into()],
                        recorded_at_ms: 1000,
                    },
                )
                .unwrap();
        }
        let mut host: Value = serde_json::from_str(
            &owner
                .store()
                .host_publication(&blocked)
                .unwrap()
                .unwrap()
                .config_json,
        )
        .unwrap();
        let profile = &mut host["runtime_profiles"]["local"];
        profile["engine"] = json!("llamacpp");
        profile["executable"] = json!("/opt/llama.cpp/bin/llama-server");
        profile["build_fingerprint"] = json!("1.1.0+17152752");
        profile["security"]["deep_park"] = json!("disabled");
        profile["args"] = json!(["--cpu-moe"]);
        owner
            .store()
            .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
                host_id: blocked.clone(),
                config_json: host.to_string(),
                boot_id: "boot-a".into(),
                fingerprint: capyctl_config::remote_resources::policy_fingerprint(&host),
                received_at_ms: 1001,
            })
            .unwrap();
    }
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    let allowed = available.clone();
    let sources = move |target: &capyctl_store::managed_configuration::HostTarget,
                        sources: Vec<String>|
          -> capyctl_management::check::PinFuture {
        assert_eq!(
            target.host_id, allowed,
            "the refused host must never pin or size"
        );
        counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            Ok(sources
                .into_iter()
                .map(|source| capyctl_protocol::pb::PinnedSource {
                    pinned: "example/model@0123456789abcdef0123456789abcdef01234567".into(),
                    source,
                    weight_bytes: Some(1 << 30),
                    ..Default::default()
                })
                .collect())
        })
    };
    let configuration =
        Arc::new(SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap());
    let router = capyctl_management::check::router(configuration, Arc::new(sources), None).layer(
        axum::Extension(capyctl_management::ui_sessions::Principal::Admin),
    );
    let mut config = json!({"name":"mixed","runtime_profile":"local","model":{"hf":"example/model"},
        "residency":"restart_only","placement":{"hosts":["host-llama","host-vllm"]}});
    let response = router
        .clone()
        .oneshot(
            Request::post("/management/v1/deployments/check")
                .header("content-type", "application/json")
                .body(Body::from(json!({"config":config}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = json_response(response).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["error"].is_null(), "{body}");
    assert_eq!(
        body["config"]["model"]["source"]["revision"], "0123456789abcdef0123456789abcdef01234567",
        "{body}"
    );
    assert!(
        !body["yaml"].as_str().unwrap().contains(&"0".repeat(40)),
        "{body}"
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let blocked_host = body["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|host| host["host_id"] == blocked)
        .unwrap();
    assert!(blocked_host["config"].is_null(), "{body}");
    assert_eq!(
        blocked_host["code"], "llamacpp_split_memory_unsupported",
        "{body}"
    );
    assert!(body["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|host| host["host_id"] == available));
    config["topology"] = json!({"tensor_parallel":2});
    let response = router
        .oneshot(
            Request::post("/management/v1/deployments/check")
                .header("content-type", "application/json")
                .body(Body::from(json!({"config":config}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = json_response(response).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        body["error"]["code"], "llamacpp_split_memory_unsupported",
        "{body}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a group must refuse before contacting any member's source provider"
    );
}

// T49 T07 (SPEC R01; ADR 0038 amendment): explicit held-out profiles are
// refused before a create or replacement can admit durable runtime work.
#[tokio::test]
async fn a_tensorrt_llm_deployment_is_refused_before_embedded_admission() {
    for version in ["1.2.1", "1.4.0rc3"] {
        for requested in ["local", "tensorrt-llm"] {
            let (_directory, state, mut config, mut host) = fixture();
            let created = json_response(
                app(state.clone(), host.clone())
                    .oneshot(request(
                        "POST",
                        "/management/v1/deployments",
                        "original",
                        json!({"config":config,"activate":false}),
                    ))
                    .await
                    .unwrap(),
            )
            .await;
            let id = created["deployment_id"].as_str().unwrap();
            hold_out_profile(&mut host, version);
            config["runtime_profile"] = json!(requested);
            config["residency"] = json!("restart_only");
            config["engine_config"] = json!({"memory":{"kv_cache":"4GiB"}});
            let router = app(state.clone(), host);
            let replacement = format!("/management/v1/deployments/{id}");
            for (method, path, body) in [
                (
                    "POST",
                    "/management/v1/deployments",
                    json!({"config":config,"activate":false}),
                ),
                (
                    "PUT",
                    replacement.as_str(),
                    json!({"config":config,"expected_revision":1}),
                ),
            ] {
                let response = router
                    .clone()
                    .oneshot(request(method, path, method, body))
                    .await
                    .unwrap();
                assert_eq!(response.status(), 400, "{version} {requested} {method}");
                let body = json_response(response).await;
                assert_eq!(body["error"]["code"], "invalid_config", "{body}");
                let message = body["error"]["message"].as_str().unwrap();
                assert!(
                    message.contains("engine_unavailable_in_release:tensorrt_llm"),
                    "{body}"
                );
                assert!(message.contains("not supported"), "{body}");
                assert!(!message.contains("returns"), "{body}");
                assert_eq!(body["error"]["retryable"], false);
                assert!(body["error"]["operation_id"].is_null());
            }
            let owner = state.lock().unwrap();
            assert_eq!(owner.store().deployment_count().unwrap(), 1);
            assert_eq!(
                owner
                    .store()
                    .effective_configuration(id)
                    .unwrap()
                    .unwrap()
                    .revision,
                1
            );
            assert!(owner.store().runtime_binding(id).unwrap().is_none());
            assert!(owner.store().resource_snapshot().unwrap().owners.is_empty());
        }
    }
}

// Model either a pre-holdout approval or a current source publication.
// Current approval filters TRT, while retaining its name for diagnostics.
fn held_out_host(
    directory: &std::path::Path,
    state: &Arc<Mutex<OwnedCoordinatorState>>,
    name: &str,
    digest: char,
    profile_name: &str,
    legacy: bool,
) -> String {
    let id = publish_host(state, name, digest, json!({}));
    let owner = state.lock().unwrap();
    let mut document: Value = serde_json::from_str(
        &owner
            .store()
            .host_publication(&id)
            .unwrap()
            .unwrap()
            .config_json,
    )
    .unwrap();
    hold_out_profile(&mut document, "1.4.0rc3");
    let profile = document["runtime_profiles"]
        .as_object_mut()
        .unwrap()
        .remove("local")
        .unwrap();
    document["runtime_profiles"][profile_name] = profile;
    document["resource_policy"]["labels"] = json!({"holdout":"yes"});
    if !legacy {
        owner
            .store()
            .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
                host_id: id.clone(),
                config_json: document.to_string(),
                boot_id: "boot-a".into(),
                fingerprint: capyctl_config::remote_resources::policy_fingerprint(&document),
                received_at_ms: 1000,
            })
            .unwrap();
        let approved: Value = serde_json::from_str(
            &owner
                .store()
                .host_publication(&id)
                .unwrap()
                .unwrap()
                .config_json,
        )
        .unwrap();
        assert!(approved["runtime_profiles"].get(profile_name).is_none());
        return id;
    }
    rusqlite::Connection::open(directory.join("srv.sqlite3"))
        .unwrap()
        .execute(
            "UPDATE approved_host_publications SET config_json=?2, fingerprint=?3 WHERE host_id=?1",
            rusqlite::params![
                id,
                document.to_string(),
                capyctl_config::remote_resources::policy_fingerprint(&document)
            ],
        )
        .unwrap();
    rusqlite::Connection::open(directory.join("srv.sqlite3"))
        .unwrap()
        .execute("DELETE FROM raw_host_publications WHERE host_id=?1", [&id])
        .unwrap();
    id
}

// T49 T07 (SPEC R01; ADR 0038 amendment A3): no held-out-only registry
// deployment is admitted, while a runnable host wins in either host order.
#[tokio::test]
async fn registry_holdout_refuses_only_the_unavailable_hosts() {
    for (requested, legacy) in [
        ("local", true),
        ("vllm", true),
        ("local", false),
        ("vllm", false),
    ] {
        for held_out_first in [true, false] {
            let (directory, state, mut config, _) = fixture();
            held_out_host(
                directory.path(),
                &state,
                "host-held",
                'e',
                requested,
                legacy,
            );
            let available = publish_host(&state, "host-available", 'f', json!({}));
            config.as_object_mut().unwrap().remove("host");
            config["devices"] = json!([{"sharing":"shared"}]);
            for phase in ["cold", "ready", "parking", "wake"] {
                config["resources"][phase]["devices"] = json!([{"sharing":"shared"}]);
            }
            config["runtime_profile"] = json!(requested);
            config["placement"] = json!({"hosts": if held_out_first {
                vec!["host-held", "host-available"]
            } else {
                vec!["host-available", "host-held"]
            }});
            let router = support::composed(
                ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
                configuration_router(Arc::new(
                    SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
                )),
            );
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    "/management/v1/deployments",
                    "mixed",
                    json!({"config":config,"activate":false}),
                ))
                .await
                .unwrap();
            let status = response.status();
            let body = json_response(response).await;
            assert_eq!(status, 202, "{requested} {held_out_first}: {body}");
            let snapshot = state.lock().unwrap().store().snapshot().unwrap();
            let deployment = snapshot
                .deployments
                .iter()
                .find(|d| d.id == body["deployment_id"].as_str().unwrap())
                .unwrap();
            assert!(deployment
                .hosts
                .iter()
                .any(|host| { host.host_id == available && host.outcome == "resolved" }));
            assert!(deployment.hosts.iter().any(|host| {
                host.host_id == "host-held"
                    && host.outcome == "refused"
                    && host.diagnostic.as_deref().is_some_and(|reason| {
                        reason.contains("engine_unavailable_in_release:tensorrt_llm")
                    })
            }));

            // An otherwise runnable host outside placement cannot defeat the
            // explicit refusal; neither can several held-out hosts together.
            held_out_host(
                directory.path(),
                &state,
                "host-held-two",
                'a',
                requested,
                legacy,
            );
            config["residency"] = json!("restart_only");
            config["engine_config"] = json!({"memory":{"kv_cache":"4GiB"}});
            for (hosts, requested_profile, selector) in [
                (json!(["host-held"]), requested, json!({})),
                (json!(["host-held"]), "tensorrt-llm", json!({})),
                (json!(["host-held", "host-held-two"]), requested, json!({})),
                (
                    json!(["host-held", "host-available"]),
                    requested,
                    json!({"holdout":"yes"}),
                ),
            ] {
                config["runtime_profile"] = json!(requested_profile);
                config["placement"] = json!({"hosts":hosts,"selector":selector});
                let response = router
                    .clone()
                    .oneshot(request(
                        "POST",
                        "/management/v1/deployments",
                        "held-only",
                        json!({"config":config,"activate":false}),
                    ))
                    .await
                    .unwrap();
                assert_eq!(response.status(), 400);
                let body = json_response(response).await;
                assert_eq!(body["error"]["code"], "invalid_config", "{body}");
                assert!(body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("engine_unavailable_in_release:tensorrt_llm"));
                assert_eq!(body["error"]["retryable"], false);
                assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 1);
            }
        }
    }
}

#[tokio::test]
async fn authenticated_configuration_accepts_replays_and_replaces_without_runtime_effects() {
    let (_directory, state, mut config, host) = fixture();
    let router = app(state.clone(), host);
    let command = json!({"config":config,"activate":false});
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "create",
            command.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let created = json_response(response).await;
    assert_eq!(created["api_version"], "1");
    assert_eq!(created["revision"], "1");
    let replay = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "create",
            command,
        ))
        .await
        .unwrap();
    assert_eq!(replay.status(), 202);
    assert_eq!(json_response(replay).await, created);
    config["routes"] = json!(["replacement"]);
    let path = format!(
        "/management/v1/deployments/{}",
        created["deployment_id"].as_str().unwrap()
    );
    let replaced = router
        .clone()
        .oneshot(request(
            "PUT",
            &path,
            "replace",
            json!({"config":config,"expected_revision":1}),
        ))
        .await
        .unwrap();
    assert_eq!(replaced.status(), 202);
    assert_eq!(json_response(replaced).await["revision"], "2");
    let owner = state.lock().unwrap();
    assert_eq!(owner.session().epoch(), 1);
    assert!(owner.store().resource_snapshot().unwrap().owners.is_empty());
    assert!(owner
        .store()
        .runtime_binding(created["deployment_id"].as_str().unwrap())
        .unwrap()
        .is_none());
    let deployment = owner
        .store()
        .get_deployment(created["deployment_id"].as_str().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(
        deployment.desired_state,
        capyctl_domain::LifecycleState::Stopped
    );
}

struct FixedShareReadings {
    owner: Arc<Mutex<OwnedCoordinatorState>>,
    observations: Mutex<Vec<capyctl_domain::resources::MemoryObservation>>,
    reads: std::sync::atomic::AtomicUsize,
}

impl capyctl_controller::coordinator::ServiceObservation for FixedShareReadings {
    fn observe(&self, _: String) -> capyctl_controller::coordinator::ObservationFuture {
        // The coordinator can own the lock independently. Wait for another
        // thread to acquire it while this callback is still blocked: a caller
        // retaining the lock across observation I/O would prevent that.
        let owner = self.owner.clone();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let probe = std::thread::spawn(move || {
            let _owner = owner.lock().unwrap();
            let _ = acquired_tx.send(());
        });
        acquired_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("observation I/O must not hold the store lock");
        probe.join().unwrap();
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let observations = self.observations.lock().unwrap().clone();
        Box::pin(async move { Ok(observations) })
    }
}

// T52: real management acceptance reads fresh domain evidence before
// resolution/freezing, for both engines, and exact retries need no new sample.
#[tokio::test]
async fn fixed_share_management_requires_fresh_capacity_and_preserves_receipt_replay() {
    use capyctl_management::configuration::ConfigurationSource;
    for engine in ["vllm", "sglang"] {
        let (_directory, owner, mut config, mut host) = fixture();
        config.as_object_mut().unwrap().remove("resources");
        config["engine_config"] = json!({"context_length": 4096, "memory": {"share": 0.1}});
        host["runtime_profiles"]["local"]["engine"] = engine.into();
        host["runtime_profiles"]["local"]["args"] = json!([]);
        host["runtime_profiles"]["local"]["security"]["admin_credential_ref"] =
            "secret://admin".into();
        let readings = Arc::new(FixedShareReadings {
            owner: owner.clone(),
            observations: Mutex::new(Vec::new()),
            reads: std::sync::atomic::AtomicUsize::new(0),
        });
        let worker = capyctl_testkit::spawn_fake_coordinator(
            owner.clone(),
            readings.clone(),
            Arc::new(|| Ok(capyctl_protocol::now_unix_ms())),
            capyctl_controller::coordinator::CoordinatorOptions::default(),
        )
        .unwrap();
        // Embedded acceptance also compares the role's physical RAM with its
        // cgroup ceiling. Inject a reading whose two agree (the real one
        // refuses inside any memory limit below the machine's RAM), so the
        // test proves the observation rules and not where it runs.
        let source = Arc::new(
            SharedConfigurationSource::new(owner.clone(), host, "owner")
                .unwrap()
                .with_observations(worker.commands())
                .with_memory_reader(Arc::new(|| {
                    capyctl_agent::memory::parse_meminfo(
                        "MemTotal: 167772160 kB\nMemAvailable: 167772160 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n",
                        1000,
                    )
                    .map_err(|error| error.to_string())
                })),
        );
        let router = support::composed(
            ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
            configuration_router(Arc::new(
                capyctl_management::actions::OwnedActionSource::new(
                    source.clone(),
                    worker.commands(),
                )
                .unwrap(),
            )),
        );
        let command = json!({"config": config, "activate": false});
        let observed = |capacity, sampled_at_ms| capyctl_domain::resources::MemoryObservation {
            domain: "unified".into(),
            capacity_bytes: capacity,
            available_bytes: capacity,
            sampled_at_ms,
            outside_processes: None,
        };
        for (key, samples) in [
            ("missing", Vec::new()),
            (
                "stale",
                vec![observed(
                    160 << 30,
                    capyctl_protocol::now_unix_ms() - 60_000,
                )],
            ),
        ] {
            *readings.observations.lock().unwrap() = samples;
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    "/management/v1/deployments",
                    key,
                    command.clone(),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), 400);
            let body = json_response(response).await;
            assert_eq!(
                body["error"]["details"]["path"],
                "engine_config.memory.share"
            );
            assert!(
                body["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("fixed_share_capacity_unobserved"),
                "{engine} {key}: {body}"
            );
        }
        *readings.observations.lock().unwrap() =
            vec![observed(160 << 30, capyctl_protocol::now_unix_ms())];
        let accepted = router
            .clone()
            .oneshot(request(
                "POST",
                "/management/v1/deployments",
                "fresh",
                command.clone(),
            ))
            .await
            .unwrap();
        assert_eq!(
            accepted.status(),
            202,
            "{engine}: {}",
            json_response(accepted).await
        );
        let accepted = json_response(accepted).await;
        let id = accepted["deployment_id"].as_str().unwrap();
        assert_eq!(
            source.effective_configuration(id).unwrap().unwrap()["effective"]["engine_config"]
                ["memory"]["share"]["total_bytes"],
            160_i64 << 30,
        );
        readings.observations.lock().unwrap().clear();
        let before_replay = readings.reads.load(std::sync::atomic::Ordering::SeqCst);
        let replayed = router
            .clone()
            .oneshot(request(
                "POST",
                "/management/v1/deployments",
                "fresh",
                command,
            ))
            .await
            .unwrap();
        assert_eq!(replayed.status(), 202);
        assert_eq!(json_response(replayed).await, accepted);
        assert_eq!(
            readings.reads.load(std::sync::atomic::Ordering::SeqCst),
            before_replay
        );
        *readings.observations.lock().unwrap() =
            vec![observed(128 << 30, capyctl_protocol::now_unix_ms())];
        config["routes"] = json!(["replacement"]);
        let replaced = router
            .oneshot(request(
                "PUT",
                &format!("/management/v1/deployments/{id}"),
                "replace-share",
                json!({"config": config, "expected_revision": 1}),
            ))
            .await
            .unwrap();
        assert_eq!(
            replaced.status(),
            202,
            "{engine}: {}",
            json_response(replaced).await
        );
        assert_eq!(json_response(replaced).await["revision"], "2");
        assert_eq!(
            source.effective_configuration(id).unwrap().unwrap()["effective"]["engine_config"]
                ["memory"]["share"]["total_bytes"],
            128_i64 << 30,
        );
        assert_eq!(owner.lock().unwrap().store().deployment_count().unwrap(), 1);
        worker.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn activation_and_inference_credentials_cannot_create_configuration() {
    let (_directory, state, config, host) = fixture();
    let router = app(state.clone(), host);
    let mut unauthorized = request(
        "POST",
        "/management/v1/deployments",
        "deny",
        json!({"config":config,"activate":false}),
    );
    unauthorized.headers_mut().insert(
        "authorization",
        format!("Bearer {INFERENCE}").parse().unwrap(),
    );
    assert_eq!(
        router.clone().oneshot(unauthorized).await.unwrap().status(),
        401
    );
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "deny",
            json!({"config":config,"activate":true}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(
        json_response(response).await["error"]["code"],
        "unsupported_capability"
    );
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 0);
}

#[derive(Default)]
struct RejectingSource(
    std::sync::atomic::AtomicUsize,
    Option<Arc<Gate>>,
    ProviderResult,
);
#[derive(Default)]
enum ProviderResult {
    #[default]
    Failure,
    Receipt(capyctl_store::managed_configuration::ManagedConfigurationReceipt),
    Panic,
}
#[derive(Default)]
struct Gate(Mutex<bool>, std::sync::Condvar);
impl Gate {
    fn release(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }
}
struct ReleaseGate(Arc<Gate>);
impl Drop for ReleaseGate {
    fn drop(&mut self) {
        self.0.release();
    }
}
impl capyctl_management::SnapshotSource for RejectingSource {
    fn snapshot(
        &self,
    ) -> Result<capyctl_store::snapshot::Snapshot, capyctl_management::SnapshotUnavailable> {
        Err(capyctl_management::SnapshotUnavailable)
    }
}
impl capyctl_management::events::EventSource for RejectingSource {
    fn events_after(
        &self,
        _: Option<&str>,
        _: usize,
    ) -> Result<capyctl_store::events::EventPage, capyctl_store::events::EventReadError> {
        Err(capyctl_store::events::EventReadError::InvalidLimit)
    }
}
impl capyctl_management::configuration::ConfigurationSource for RejectingSource {
    fn deployment_source(
        &self,
        _: &str,
    ) -> Result<Option<Value>, capyctl_management::configuration::ConfigurationFailure> {
        Err(capyctl_management::configuration::ConfigurationFailure::Unsupported)
    }
    fn accept(
        &self,
        _: &str,
        _: capyctl_management::configuration::ConfigurationCommand,
    ) -> Result<
        capyctl_store::managed_configuration::ManagedConfigurationReceipt,
        capyctl_management::configuration::ConfigurationFailure,
    > {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(gate) = &self.1 {
            let guard = gate.0.lock().unwrap();
            let _ = gate
                .1
                .wait_timeout_while(guard, std::time::Duration::from_secs(30), |released| {
                    !*released
                })
                .unwrap();
        }
        match &self.2 {
            ProviderResult::Failure => {
                Err(capyctl_management::configuration::ConfigurationFailure::Internal)
            }
            ProviderResult::Receipt(receipt) => Ok(receipt.clone()),
            ProviderResult::Panic => panic!("test-only private provider diagnostic"),
        }
    }
}
fn rejecting_app(source: Arc<RejectingSource>) -> axum::Router {
    support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(source),
    )
}
fn raw_request(method: &str, path: &str, body: &str) -> Request<Body> {
    let mut value = request(method, path, "syntax", Value::Null);
    *value.body_mut() = Body::from(body.to_owned());
    value
}

#[tokio::test]
async fn malformed_envelopes_never_reach_command_provider() {
    let source = Arc::new(RejectingSource::default());
    let router = rejecting_app(source.clone());
    for body in [
        "",
        "null",
        "[]",
        "{}",
        r#"{"config":{},"activate":false,"extra":0}"#,
        r#"{"config":{},"activate":false,"activate":false}"#,
        r#"{"config":{"nested":{"a":1,"a":2}},"activate":false}"#,
        r#"{"config":{"a":1,"\u0061":2},"activate":false}"#,
        r#"{"config":{},"activate":"false"}"#,
        r#"{"config":{},"activate":false} {}"#,
    ] {
        let response = router
            .clone()
            .oneshot(raw_request("POST", "/management/v1/deployments", body))
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "body: {body}");
    }
    let deep = format!(
        "{{\"config\":{}0{},\"activate\":false}}",
        "[".repeat(150),
        "]".repeat(150)
    );
    assert_eq!(
        router
            .clone()
            .oneshot(raw_request("POST", "/management/v1/deployments", &deep))
            .await
            .unwrap()
            .status(),
        400
    );
    let oversized = " ".repeat((1 << 20) + 1);
    assert_eq!(
        router
            .clone()
            .oneshot(raw_request(
                "POST",
                "/management/v1/deployments",
                &oversized
            ))
            .await
            .unwrap()
            .status(),
        413
    );
    let target = format!("/management/v1/deployments/{}", ulid::Ulid::new());
    for revision in ["0", "-1", "1.0", "\"1\"", "9223372036854775808", "null"] {
        let body = format!("{{\"config\":{{}},\"expected_revision\":{revision}}}");
        assert_eq!(
            router
                .clone()
                .oneshot(raw_request("PUT", &target, &body))
                .await
                .unwrap()
                .status(),
            400
        );
    }
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn ambiguous_headers_queries_and_targets_never_reach_provider() {
    let source = Arc::new(RejectingSource::default());
    let router = rejecting_app(source.clone());
    for case in 0..9 {
        let mut command = request(
            "POST",
            "/management/v1/deployments",
            "syntax",
            json!({"config":{},"activate":false}),
        );
        let headers = command.headers_mut();
        match case {
            0 => {
                headers.remove("idempotency-key");
            }
            1 => {
                headers.append("idempotency-key", "second".parse().unwrap());
            }
            2 => {
                headers.insert("idempotency-key", " ".parse().unwrap());
            }
            3 => {
                headers.insert("idempotency-key", "x".repeat(257).parse().unwrap());
            }
            4 => {
                headers.remove("content-type");
            }
            5 => {
                headers.append("content-type", "application/json".parse().unwrap());
            }
            6 => {
                headers.insert("content-type", "text/plain".parse().unwrap());
            }
            7 => {
                headers.insert("content-encoding", "identity".parse().unwrap());
            }
            8 => {
                *command.uri_mut() = "/management/v1/deployments?activate=false".parse().unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(
            router.clone().oneshot(command).await.unwrap().status(),
            400,
            "case {case}"
        );
    }
    for id in [
        "bad",
        "01arz3ndektsv4rrffq69g5fav",
        "%30%31ARZ3NDEKTSV4RRFFQ69G5FAV",
    ] {
        assert_eq!(
            router
                .clone()
                .oneshot(request(
                    "PUT",
                    &format!("/management/v1/deployments/{id}"),
                    "syntax",
                    json!({"config":{},"expected_revision":1})
                ))
                .await
                .unwrap()
                .status(),
            400
        );
    }
    let mut duplicate_auth = request(
        "POST",
        "/management/v1/deployments",
        "syntax",
        json!({"config":{},"activate":false}),
    );
    duplicate_auth.headers_mut().append(
        "authorization",
        format!("Bearer {MANAGEMENT}").parse().unwrap(),
    );
    assert_eq!(
        router
            .clone()
            .oneshot(duplicate_auth)
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "valid",
            json!({"config":{},"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(
        json_response(response).await["error"]["message"],
        "Management command failed"
    );
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_requests_retain_command_capacity_until_blocking_work_finishes() {
    let gate = Arc::new(Gate::default());
    let _release_on_failure = ReleaseGate(gate.clone());
    let source = Arc::new(RejectingSource(
        Default::default(),
        Some(gate.clone()),
        ProviderResult::Failure,
    ));
    let router = rejecting_app(source.clone());
    let mut requests = Vec::new();
    for index in 0..2 {
        requests.push(tokio::spawn(router.clone().oneshot(request(
            "POST",
            "/management/v1/deployments",
            &format!("blocking-{index}"),
            json!({"config":{},"activate":false}),
        ))));
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while source.0.load(std::sync::atomic::Ordering::SeqCst) != 2 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    for pending in requests {
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
    }
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "overflow",
            json!({"config":{},"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(json_response(response).await["error"]["code"], "queue_full");
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    // Every command route shares the same capacity; separate route budgets would
    // permit unbounded growth as management commands are added.
    let replacement = router
        .clone()
        .oneshot(request(
            "PUT",
            "/management/v1/deployments/01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "overflow",
            json!({"expected_revision":1,"config":{}}),
        ))
        .await
        .unwrap();
    assert_eq!(replacement.status(), 429);
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 2);
    // Read capacity is independent: the snapshot provider's closed error is 500,
    // not the command queue's 429.
    let read = Request::builder()
        .uri("/management/v1/snapshot")
        .header("authorization", format!("Bearer {MANAGEMENT}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(router.clone().oneshot(read).await.unwrap().status(), 500);
    gate.release();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    "/management/v1/deployments",
                    "after",
                    json!({"config":{},"activate":false}),
                ))
                .await
                .unwrap();
            if response.status() != 429 {
                assert_eq!(response.status(), 500);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

// T08 T30 (#344): accepted identity survives activation failure; a fresh
// creation must explain which object holds the name and how to recover it.
#[tokio::test]
async fn a_failed_deployment_keeps_its_name_with_actionable_recovery() {
    let (directory, state, config, host) = fixture();
    let router = app(state.clone(), host);
    let created = json_response(
        router
            .clone()
            .oneshot(request(
                "POST",
                "/management/v1/deployments",
                "first",
                json!({"config":config,"activate":false}),
            ))
            .await
            .unwrap(),
    )
    .await;
    let id = created["deployment_id"].as_str().unwrap();
    let sql = rusqlite::Connection::open(directory.path().join("srv.sqlite3")).unwrap();
    sql.execute(
        "INSERT INTO operations(id,deployment_id,kind,state,error_code) VALUES('failed-activation',?1,'initialize','failed','launch_failed')",
        [id],
    ).unwrap();
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "second",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    let body = json_response(response).await;
    assert_eq!(
        body["error"]["code"], "failed_deployment_name_held",
        "{body}"
    );
    let message = body["error"]["message"].as_str().unwrap();
    for needle in [
        "name is held by an earlier failed deployment",
        &format!("capyctl start deployment {id} --wait"),
        &format!("capyctl delete deployment {id} --stop"),
        "--revision 1 --file <deployment.yaml>",
    ] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert_eq!(body["error"]["details"]["deployment_id"], id);
    assert_eq!(body["error"]["details"]["revision"], "1");
    assert_eq!(body["error"]["retryable"], false);
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 1);
    // A launch which gave up before its Initialize deadline is reported as
    // failed by the CLI too, even while its durable operation stays pending.
    sql.execute(
        "UPDATE operations SET state='pending',error_code=NULL WHERE id='failed-activation'",
        [],
    )
    .unwrap();
    sql.execute(
        "INSERT INTO journal_entries(id,operation_id,state,evidence) VALUES('given-up','failed-activation','given_up','launch refused')",
        [],
    ).unwrap();
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "after-giving-up",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(
        json_response(response).await["error"]["code"],
        "failed_deployment_name_held"
    );
    // A later successful activation returns to the ordinary name/route
    // collision diagnostic, without deleting or replacing the object.
    sql.execute(
        "INSERT INTO operations(id,deployment_id,kind,state) VALUES('recovered',?1,'initialize','succeeded')",
        [id],
    ).unwrap();
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "after-recovery",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(
        json_response(response).await["error"]["code"],
        "route_conflict"
    );
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 1);
}

#[tokio::test]
async fn durable_conflicts_are_closed_and_do_not_replace_configuration() {
    let (_directory, state, mut config, host) = fixture();
    let router = app(state.clone(), host);
    let created = json_response(
        router
            .clone()
            .oneshot(request(
                "POST",
                "/management/v1/deployments",
                "first",
                json!({"config":config,"activate":false}),
            ))
            .await
            .unwrap(),
    )
    .await;
    let path = format!(
        "/management/v1/deployments/{}",
        created["deployment_id"].as_str().unwrap()
    );
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "another",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(
        json_response(response).await["error"]["code"],
        "route_conflict"
    );
    config["routes"] = json!(["changed"]);
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "first",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(
        json_response(response).await["error"]["code"],
        "idempotency_conflict"
    );
    let response = router
        .clone()
        .oneshot(request(
            "PUT",
            &path,
            "stale",
            json!({"config":config,"expected_revision":2}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    assert_eq!(
        json_response(response).await["error"]["code"],
        "revision_conflict"
    );
    let missing = format!("/management/v1/deployments/{}", ulid::Ulid::new());
    let response = router
        .oneshot(request(
            "PUT",
            &missing,
            "missing",
            json!({"config":config,"expected_revision":1}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(json_response(response).await["error"]["code"], "not_found");
    let owner = state.lock().unwrap();
    assert_eq!(owner.store().deployment_count().unwrap(), 1);
    assert!(owner.store().resource_snapshot().unwrap().owners.is_empty());
}

#[tokio::test]
async fn corrupt_receipts_and_provider_panics_never_escape_as_success() {
    let valid = capyctl_store::managed_configuration::ManagedConfigurationReceipt {
        version: 1,
        operation_id: ulid::Ulid::new().to_string(),
        deployment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".into(),
        revision: 1,
        generation: 1,
        resource_policy_revision: 1,
        accepted_at_ms: 1,
    };
    for case in 0..9 {
        let mut receipt = valid.clone();
        match case {
            0 => receipt.version = 2,
            1 => receipt.operation_id = "private diagnostic".into(),
            2 => receipt.deployment_id = receipt.deployment_id.to_lowercase(),
            3 => receipt.revision = 0,
            4 => receipt.generation = 0,
            5 => receipt.resource_policy_revision = 0,
            6 => receipt.accepted_at_ms = -1,
            _ => (),
        }
        let outcome = if case == 7 {
            ProviderResult::Panic
        } else {
            ProviderResult::Receipt(receipt)
        };
        let router = rejecting_app(Arc::new(RejectingSource(Default::default(), None, outcome)));
        let response = router
            .oneshot(request(
                "POST",
                "/management/v1/deployments",
                "receipt",
                json!({"config":{},"activate":false}),
            ))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            if case == 8 { 202 } else { 500 },
            "case {case}"
        );
        let body = json_response(response).await;
        assert!(!body.to_string().contains("private"));
        if case == 8 {
            assert_eq!(body["revision"], "1");
        }
    }
}

#[tokio::test]
async fn response_deadline_does_not_cancel_started_provider_work() {
    let gate = Arc::new(Gate::default());
    let _release_on_failure = ReleaseGate(gate.clone());
    let source = Arc::new(RejectingSource(
        Default::default(),
        Some(gate.clone()),
        ProviderResult::Failure,
    ));
    let router = rejecting_app(source.clone());
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(17),
        router.oneshot(request(
            "POST",
            "/management/v1/deployments",
            "deadline",
            json!({"config":{},"activate":false}),
        )),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), 504);
    assert_eq!(
        json_response(response).await["error"]["code"],
        "deadline_exceeded"
    );
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!*gate.0.lock().unwrap());
    gate.release();
}

#[tokio::test]
async fn slow_bodies_time_out_without_provider_work_and_release_capacity() {
    let source = Arc::new(RejectingSource::default());
    let router = rejecting_app(source.clone());
    let mut pending = request(
        "POST",
        "/management/v1/deployments",
        "slow",
        json!({"config":{},"activate":false}),
    );
    *pending.body_mut() = Body::from_stream(futures::stream::pending::<
        Result<axum::body::Bytes, std::io::Error>,
    >());
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(7),
        router.clone().oneshot(pending),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), 504);
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 0);
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "after",
            json!({"config":{},"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn current_policy_is_composed_without_breaking_historical_retries() {
    let (_directory, state, mut config, host) = fixture();
    config.as_object_mut().unwrap().remove("request_deadline");
    let router = app(state.clone(), host.clone());
    let command = json!({"config":config,"activate":false});
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "historical",
            command.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let created = json_response(response).await;
    {
        let owner = state.lock().unwrap();
        let host_id = host["name"].as_str().unwrap();
        let mut policy = owner.store().resource_policy(host_id).unwrap().unwrap();
        policy.controls.queue.request_deadline_ms = 100_000;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        owner
            .store()
            .update_resource_policy(
                owner.session(),
                "owner",
                host_id,
                1,
                "policy-change",
                &policy.controls,
                &[capyctl_domain::resources::MemoryObservation {
                    domain: "unified".into(),
                    capacity_bytes: 64_i64 << 30,
                    available_bytes: 64_i64 << 30,
                    sampled_at_ms: now,
                    outside_processes: None,
                }],
                now,
            )
            .unwrap();
    }
    let replay = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "historical",
            command.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(replay.status(), 202);
    assert_eq!(json_response(replay).await, created);
    // Reconstructed provider retains the same owner/session, but current profile
    // removal must not invalidate an already accepted historical command.
    let mut removed_profiles = host;
    removed_profiles["runtime_profiles"] = json!({});
    let replay = app(state.clone(), removed_profiles)
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "historical",
            command,
        ))
        .await
        .unwrap();
    assert_eq!(replay.status(), 202);
    assert_eq!(json_response(replay).await, created);
    config["name"] = json!("current-policy");
    config["routes"] = json!(["current-policy"]);
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "new-policy",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(state.lock().unwrap().session().epoch(), 1);
}

// T07, T16, T33: registry selection uses authenticated host identity, preserves
// disjoint resource keys, and retains the source needed for remote execution.
#[tokio::test]
async fn registry_configuration_freezes_selected_host_and_replays() {
    let (_directory, state, mut config, mut host) = fixture();
    let host_id = {
        let owner = state.lock().unwrap();
        owner
            .store()
            .create_host_invitation(&"b".repeat(64), "host-a", 100, 0)
            .unwrap();
        let cert = owner
            .store()
            .redeem_host_invitation(
                &capyctl_store::enrollment::Redemption {
                    invitation_digest: "b".repeat(64),
                    transaction_id: "remote-config".into(),
                    host_name: "host-a".into(),
                    key_digest: "c".repeat(64),
                    csr_digest: "d".repeat(64),
                },
                1,
                |id| {
                    Ok(capyctl_store::enrollment::CertificateRecord {
                        host_id: id.into(),
                        fingerprint: "a".repeat(64),
                        certificate_pem: "certificate".into(),
                        expires_unix: 500,
                    })
                },
            )
            .unwrap();
        host["name"] = "host-a".into();
        host["state_dir"] = "/home/operator/host".into();
        host["identity_dir"] = "/home/operator/host/identity".into();
        let publication = capyctl_store::host_publication::HostPublication {
            host_id: cert.host_id.clone(),
            config_json: host.to_string(),
            boot_id: "boot-a".into(),
            fingerprint: capyctl_config::remote_resources::policy_fingerprint(&host),
            received_at_ms: 1000,
        };
        owner
            .store()
            .publish_host_configuration(&publication)
            .unwrap();
        let local = capyctl_config::remote_resources::local_host_document(&host).unwrap();
        let policy = capyctl_config::effective::normalize_host_policy(&local).unwrap();
        owner
            .store()
            .import_remote_resource_policy(
                owner.session(),
                &cert.host_id,
                &policy,
                &[capyctl_domain::resources::MemoryObservation {
                    domain: "unified".into(),
                    capacity_bytes: 64_i64 << 30,
                    available_bytes: 64_i64 << 30,
                    sampled_at_ms: 1000,
                    outside_processes: None,
                }],
                1000,
            )
            .unwrap();
        cert.host_id
    };
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
        )),
    );
    config["host"] = "host-a".into();
    let body = json!({"config":config,"activate":false});
    let accepted = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "remote-create",
            body.clone(),
        ))
        .await
        .unwrap();
    let status = accepted.status();
    let accepted = json_response(accepted).await;
    assert_eq!(status, 202, "{accepted}");
    let replay = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "remote-create",
            body,
        ))
        .await
        .unwrap();
    assert_eq!(replay.status(), 202);
    assert_eq!(json_response(replay).await, accepted);
    {
        let owner = state.lock().unwrap();
        let source = owner
            .store()
            .managed_configuration_source(accepted["deployment_id"].as_str().unwrap(), 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            source["devices"][0]["id"],
            capyctl_config::remote_resources::ledger_key(&host_id, "device", "gpu0")
        );
        let restored =
            capyctl_config::remote_resources::local_deployment_document(&host_id, &source).unwrap();
        config.as_object_mut().unwrap().remove("host");
        assert_eq!(restored, config);
    }
    config["host"] = "unknown-host".into();
    let denied = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "unknown-create",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), 503);
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 1);
}

/// ADR 0014 §7 (WE3): a deploy returns with its checkpoint digest pending
/// (`checkpoint_digest_pending`) until a host holding the checkpoint measures
/// it, including a deploy whose memory request derives from the weights.
// T14
#[tokio::test]
async fn a_deploy_returns_with_its_checkpoint_digest_pending() {
    let (_directory, state, mut config, host) = fixture();
    let router = app(state.clone(), host);
    let created = json_response(
        router
            .clone()
            .oneshot(request(
                "POST",
                "/management/v1/deployments",
                "declared",
                json!({"config":config,"activate":false}),
            ))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(created["checkpoint_digest"], "pending");
    config["name"] = json!("derived");
    config["routes"] = json!(["derived"]);
    config.as_object_mut().unwrap().remove("resources");
    config["engine_config"]["memory"] = json!({"kv_cache": "4GiB"});
    let derived = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "derived",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(derived.status(), 202);
    let derived = json_response(derived).await;
    assert_eq!(derived["checkpoint_digest"], "pending");
    let owner = state.lock().unwrap();
    let record = owner
        .store()
        .checkpoint_digest(derived["deployment_id"].as_str().unwrap(), 1)
        .unwrap()
        .unwrap();
    assert!(record.provisional, "activation waits for the digest");
}

/// Enroll and publish one registry host with the given placement labels.
fn publish_host(
    state: &Arc<Mutex<OwnedCoordinatorState>>,
    name: &str,
    digest: char,
    labels: Value,
) -> String {
    let owner = state.lock().unwrap();
    let invitation = digest.to_string().repeat(64);
    owner
        .store()
        .create_host_invitation(&invitation, name, 100, 0)
        .unwrap();
    let cert = owner
        .store()
        .redeem_host_invitation(
            &capyctl_store::enrollment::Redemption {
                invitation_digest: invitation,
                transaction_id: format!("tx-{name}"),
                host_name: name.into(),
                key_digest: "c".repeat(64),
                csr_digest: "d".repeat(64),
            },
            1,
            |id| {
                Ok(capyctl_store::enrollment::CertificateRecord {
                    host_id: id.into(),
                    fingerprint: digest.to_string().repeat(64),
                    certificate_pem: "certificate".into(),
                    expires_unix: 500,
                })
            },
        )
        .unwrap();
    let (_, mut host) = {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../capyctl-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        (
            fixture["input"]["deployment"].clone(),
            fixture["input"]["host"].clone(),
        )
    };
    host["name"] = name.into();
    host["state_dir"] = format!("/home/operator/{name}").into();
    host["identity_dir"] = format!("/home/operator/{name}/identity").into();
    host["resource_policy"]["labels"] = labels;
    owner
        .store()
        .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
            host_id: cert.host_id.clone(),
            config_json: host.to_string(),
            boot_id: "boot-a".into(),
            fingerprint: capyctl_config::remote_resources::policy_fingerprint(&host),
            received_at_ms: 1000,
        })
        .unwrap();
    let local = capyctl_config::remote_resources::local_host_document(&host).unwrap();
    let policy = capyctl_config::effective::normalize_host_policy(&local).unwrap();
    owner
        .store()
        .import_remote_resource_policy(
            owner.session(),
            &cert.host_id,
            &policy,
            &[capyctl_domain::resources::MemoryObservation {
                domain: "unified".into(),
                capacity_bytes: 64_i64 << 30,
                available_bytes: 64_i64 << 30,
                sampled_at_ms: 1000,
                outside_processes: None,
            }],
            1000,
        )
        .unwrap();
    cert.host_id
}

/// ADR 0013 §2–3: a registry deployment is resolved against every allowed
/// host whose published labels satisfy its selector; a host that does not is
/// recorded refused with its reason and is never a candidate, and a
/// deployment no allowed host can take is refused.
// T03 T14 T16
#[tokio::test]
async fn registry_resolves_every_allowed_host_the_selector_matches() {
    let (_directory, state, mut config, _) = fixture();
    let a = publish_host(&state, "host-a", 'e', json!({"gpu": "gb10"}));
    let b = publish_host(&state, "host-b", 'f', json!({"gpu": "other"}));
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
        )),
    );
    config["instances"] = json!(1);
    config["placement"] = json!({"hosts": ["host-a", "host-b"], "selector": {"gpu": "gb10"}});
    config["devices"] = json!([{"sharing": "shared"}]);
    for phase in ["cold", "ready", "parking", "wake"] {
        config["resources"][phase]["devices"] = json!([{"sharing": "shared"}]);
    }
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "selected",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    let status = response.status();
    let body = json_response(response).await;
    assert_eq!(status, 202, "{body}");
    let id = body["deployment_id"].as_str().unwrap().to_owned();
    let snapshot = state.lock().unwrap().store().snapshot().unwrap();
    let deployment = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
    let hosts: Vec<_> = deployment
        .hosts
        .iter()
        .map(|h| (h.host_id.clone(), h.outcome.clone(), h.diagnostic.clone()))
        .collect();
    assert!(hosts.contains(&(a, "resolved".into(), None)), "{hosts:?}");
    assert!(
        hosts.contains(&(
            "host-b".into(),
            "refused".into(),
            Some("selector_mismatch".into())
        )),
        "{hosts:?}"
    );
    let _ = b;
    // No allowed host carries the label: refused as a whole.
    config["name"] = json!("nowhere");
    config["routes"] = json!(["nowhere"]);
    config["placement"]["selector"] = json!({"gpu": "h100"});
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "nowhere",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
}

/// SPEC §15.3 / §14: a deploy the configuration refuses names why, exactly as
/// `validate config` does, instead of a bare "Invalid deployment
/// configuration" (found live 2026-09-23 in the two-host matrix).
// T03
#[tokio::test]
async fn a_refused_deploy_names_its_configuration_reason() {
    let (_directory, state, mut config, host) = fixture();
    let router = app(state, host);
    config["engine_config"]["accept_extra_args"] = json!(true);
    config["engine_config"]["extra_args"] = json!(["--port", "9000"]);
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "refused",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body = json_response(response).await;
    assert_eq!(body["error"]["code"], "invalid_config", "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("Invalid deployment configuration: "),
        "{message}"
    );
    assert!(message.contains("engine_config.extra_args"), "{message}");
    assert!(message.contains("reserved option `--port`"), "{message}");
    assert_eq!(
        body["error"]["details"]["path"], "engine_config.extra_args",
        "{body}"
    );
    assert!(
        !message.contains("9000"),
        "values are never echoed: {message}"
    );
}

/// SPEC §8.2: `inspect deployment --effective-config` exposes the resolved
/// configuration and its provenance with secrets redacted; it was unsupported
/// on the server role (found live 2026-09-23).
// T14
#[tokio::test]
async fn effective_configuration_is_served_with_provenance_and_redacted_secrets() {
    let (_directory, state, mut config, host) = fixture();
    config["engine_config"]["accept_extra_args"] = json!(true);
    config["engine_config"]["extra_args"] = json!(["--seed", "7"]);
    let router = app(state, host);
    let created = json_response(
        router
            .clone()
            .oneshot(request(
                "POST",
                "/management/v1/deployments",
                "effective",
                json!({"config":config,"activate":false}),
            ))
            .await
            .unwrap(),
    )
    .await;
    let id = created["deployment_id"].as_str().unwrap().to_owned();
    for target in [id.as_str(), "toy"] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/management/v1/deployments/{target}/effective-config"
                    ))
                    .header("authorization", format!("Bearer {MANAGEMENT}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{target}");
        let view = json_response(response).await;
        assert_eq!(view["deployment_id"], id.as_str(), "{view}");
        assert_eq!(view["revision"], 1, "{view}");
        let effective = &view["effective"];
        assert_eq!(effective["name"], "toy", "{view}");
        // Provenance: what the deployment declared and what capyctl derived.
        assert!(
            effective["engine_config"]["provenance"].is_object(),
            "{view}"
        );
        assert_eq!(
            effective["engine_config"]["extra_args"],
            json!(["--seed", "7"]),
            "{view}"
        );
        // The credential reference is redacted, never shown.
        let text = view.to_string();
        assert!(!text.contains("secret://engine-key"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
        assert!(view["hosts"].is_array(), "{view}");
    }
    let unknown = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/management/v1/deployments/nope/effective-config")
                .header("authorization", format!("Bearer {MANAGEMENT}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
}

// T47 T14 (SPEC §15.1, §8.2; owner decision 2026-12-02): the management
// projection preserves the resolved embeddings API and engine build without
// adding a certification label, for both the old qualified build and others.
#[tokio::test]
async fn embeddings_effective_configuration_has_no_certification_label() {
    for build in ["0.32.0", "0.34.0"] {
        let (_directory, state, mut config, mut host) = fixture();
        config["api"] = json!("embeddings");
        host["runtime_profiles"]["local"]["build_fingerprint"] = json!(build);
        let router = app(state, host);
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/management/v1/deployments",
                "embeddings",
                json!({"config": config, "activate": false}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), 202, "{build}");
        let created = json_response(response).await;
        let id = created["deployment_id"].as_str().unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .uri(format!("/management/v1/deployments/{id}/effective-config"))
                    .header("authorization", format!("Bearer {MANAGEMENT}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{build}");
        let view = json_response(response).await;
        assert_eq!(view["effective"]["api"], "embeddings", "{view}");
        assert_eq!(view["effective"]["profile"]["build_fingerprint"], build);
        assert!(view["effective"].get("certification").is_none(), "{view}");
        for host in view["hosts"].as_array().unwrap() {
            assert!(host["effective"].get("certification").is_none(), "{view}");
        }
    }
}

/// SPEC §8.2: secrets in engine arguments are redacted in the effective view,
/// whether written as `--option value` or `--option=value`.
// T14
#[test]
fn effective_view_redacts_secret_argument_values() {
    let mut value = json!({
        "engine_config": {"extra_args": ["--hf-token", "hf_a", "--api-key=k_b", "--seed", "7"]},
        "profile": {"args": ["--admin-password", "p_c"], "security": {"credential_ref": "secret://x"}},
    });
    capyctl_management::configuration::redact_effective(&mut value);
    let text = value.to_string();
    for secret in ["hf_a", "k_b", "p_c", "secret://x"] {
        assert!(!text.contains(secret), "{text}");
    }
    assert_eq!(value["engine_config"]["extra_args"][3], "--seed");
    assert_eq!(value["engine_config"]["extra_args"][4], "7");
    assert_eq!(value["engine_config"]["extra_args"][0], "--hf-token");
    assert_eq!(
        value["engine_config"]["extra_args"][2],
        "--api-key=[redacted]"
    );
    // Ordinary settings whose names merely contain such a word stay visible.
    let mut ordinary = json!({"max_total_tokens": 4096, "tokenizer_workers": 2,
                              "extra_args": ["--max-num-batched-tokens", "8192"]});
    let before = ordinary.clone();
    capyctl_management::configuration::redact_effective(&mut ordinary);
    assert_eq!(ordinary, before);
}

/// ADR 0028 §2.1 (R10): the effective configuration shows every engine
/// environment name with its source and never a value, from the profile or
/// the deployment, in the deployment's view and in each host's.
// T37
#[tokio::test]
async fn effective_configuration_shows_engine_env_names_never_values() {
    let (_directory, state, mut config, mut host) = fixture();
    host["runtime_profiles"]["local"]["env"]["PROFILE_FLAG"] = json!("zq-profile-value");
    host["runtime_profiles"]["local"]["security"]["approved_env"] = json!(["DEPLOY_FLAG"]);
    config["engine_config"]["env"] = json!({"DEPLOY_FLAG": "zq-deploy-value"});
    let router = app(state, host);
    let (status, created) = deploy(&router, "env-effective", &config).await;
    assert!(created["deployment_id"].is_string(), "{status} {created}");
    let response = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/management/v1/deployments/toy/effective-config")
                .header("authorization", format!("Bearer {MANAGEMENT}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let view = json_response(response).await;
    let text = view.to_string();
    for value in ["zq-profile-value", "zq-deploy-value"] {
        assert!(!text.contains(value), "{text}");
    }
    let effective = &view["effective"];
    assert_eq!(
        effective["engine_env"]["vars"]["DEPLOY_FLAG"],
        json!(["<redacted>", "deployment"]),
        "{view}"
    );
    assert_eq!(
        effective["engine_env"]["vars"]["PROFILE_FLAG"],
        json!(["<redacted>", "profile"]),
        "{view}"
    );
    assert_eq!(effective["profile"]["env"]["PROFILE_FLAG"], "<redacted>");
}

/// ADR 0028 §2.1 (R10): the redaction keeps every name and source and
/// replaces every value, wherever an engine environment appears.
// T37
#[test]
fn effective_view_redacts_engine_env_values() {
    let mut value = json!({
        "profile": {"env": {"A_FLAG": "a-value"}},
        "engine_config": {"declared": {"env": {"B_FLAG": "b-value"}}},
        "engine_env": {"vars": {"A_FLAG": ["a-value", "profile"], "B_FLAG": ["b-value", "deployment"]}},
    });
    capyctl_management::configuration::redact_effective(&mut value);
    assert_eq!(
        value,
        json!({
            "profile": {"env": {"A_FLAG": "<redacted>"}},
            "engine_config": {"declared": {"env": {"B_FLAG": "<redacted>"}}},
            "engine_env": {"vars": {"A_FLAG": ["<redacted>", "profile"],
                "B_FLAG": ["<redacted>", "deployment"]}},
        })
    );
}

/// ADR 0008: a deployment declaring a remote source is refused on a host that
/// turned its kind off (`model_source_denied` names why), accepted on one that
/// allows it (the default since the owner decision of 2026-09-25), and its
/// store key is listed as referenced for `capyctl prune sources`.
// T14
#[tokio::test]
async fn remote_sources_follow_the_host_policy_and_are_listed_as_referenced() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let (_directory, state, mut config, mut host) = fixture();
    let model = config["model"].as_object_mut().unwrap();
    model.remove("path");
    model.insert(
        "source".into(),
        json!({"huggingface": {"repo": "Qwen/Qwen3-4B", "revision": sha}}),
    );
    host["model_sources"] = json!({"huggingface": "disabled"});
    let refused = app(state.clone(), host.clone())
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "denied",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert!(refused.status().is_client_error(), "{}", refused.status());
    let body = json_response(refused).await;
    assert_eq!(body["error"]["details"]["path"], "model.source", "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("model source denied by host policy"),
        "{message}"
    );

    // Unstated, the default allows it.
    host.as_object_mut().unwrap().remove("model_sources");
    let router = app(state, host);
    let created = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "allowed",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(created.status(), 202);
    let listed = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/management/v1/model-sources")
                .header("authorization", format!("Bearer {MANAGEMENT}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(listed.status(), 200);
    let body = json_response(listed).await;
    assert_eq!(
        body["referenced"],
        json!([format!("sources/huggingface/Qwen--Qwen3-4B@{sha}")]),
        "{body}"
    );
}

/// ADR 0018 §7 (owner decision 2026-09-25): a deploy naming a runtime profile
/// no allowed host publishes is refused at once and nothing is stored; the
/// refusal names the profile, each host with what it publishes, and the fix.
// T03 T07
#[tokio::test]
async fn a_deploy_naming_an_unpublished_profile_fails_fast() {
    let (_directory, state, mut config, _) = fixture();
    publish_host(&state, "host-a", 'e', json!({}));
    publish_host(&state, "host-b", 'f', json!({}));
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
        )),
    );
    config["instances"] = json!(1);
    config["placement"] = json!({"hosts": ["host-a", "host-b"]});
    config["devices"] = json!([{"sharing": "shared"}]);
    for phase in ["cold", "ready", "parking", "wake"] {
        config["resources"][phase]["devices"] = json!([{"sharing": "shared"}]);
    }
    let before = state
        .lock()
        .unwrap()
        .store()
        .snapshot()
        .unwrap()
        .deployments
        .len();
    let mut missing = config.clone();
    missing["runtime_profile"] = json!("vllm-patched");
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "missing",
            json!({"config":missing,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    let body = json_response(response).await;
    assert_eq!(body["error"]["code"], "profile_not_published", "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    for needle in [
        "vllm-patched",
        "host-a",
        "host-b",
        "local",
        "capyctl engine add",
        "--name vllm-patched",
    ] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert_eq!(body["error"]["details"]["profile"], "vllm-patched");
    assert_eq!(
        body["error"]["details"]["hosts"]["host-a"],
        json!(["local"]),
        "{body}"
    );
    assert_eq!(
        state
            .lock()
            .unwrap()
            .store()
            .snapshot()
            .unwrap()
            .deployments
            .len(),
        before,
        "nothing stored"
    );
    // The same deployment naming a published profile is accepted.
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "present",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
}

/// ADR 0018 §7: the embedded (standalone) host fails fast the same way.
// T03 T07
#[tokio::test]
async fn an_embedded_deploy_naming_an_unpublished_profile_fails_fast() {
    let (_directory, state, mut config, host) = fixture();
    let router = app(state.clone(), host);
    config["runtime_profile"] = json!("sglang");
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "embedded",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    let body = json_response(response).await;
    assert_eq!(body["error"]["code"], "profile_not_published", "{body}");
    assert!(state
        .lock()
        .unwrap()
        .store()
        .snapshot()
        .unwrap()
        .deployments
        .is_empty());
}

/// ADR 0018 §7: when another allowed host publishes the profile, the deploy
/// is accepted and a host that lacks it is recorded refused with the closed
/// diagnostic `profile_not_published`, never a candidate.
// T03 T07
#[tokio::test]
async fn a_host_lacking_the_profile_is_refused_while_another_has_it() {
    let (_directory, state, mut config, _) = fixture();
    let a = publish_host(&state, "host-a", 'e', json!({}));
    let b = publish_host(&state, "host-b", 'f', json!({}));
    {
        // host-b re-publishes with its only profile under another name.
        let owner = state.lock().unwrap();
        let mut document: Value = serde_json::from_str(
            &owner
                .store()
                .host_publication(&b)
                .unwrap()
                .unwrap()
                .config_json,
        )
        .unwrap();
        let profile = document["runtime_profiles"]["local"].take();
        document["runtime_profiles"] = json!({ "sglang": profile });
        owner
            .store()
            .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
                host_id: b.clone(),
                config_json: document.to_string(),
                boot_id: "boot-b".into(),
                fingerprint: capyctl_config::remote_resources::policy_fingerprint(&document),
                received_at_ms: 2000,
            })
            .unwrap();
    }
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
        )),
    );
    config["instances"] = json!(1);
    config["placement"] = json!({"hosts": ["host-a", "host-b"]});
    config["devices"] = json!([{"sharing": "shared"}]);
    for phase in ["cold", "ready", "parking", "wake"] {
        config["resources"][phase]["devices"] = json!([{"sharing": "shared"}]);
    }
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "partial",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    let status = response.status();
    let body = json_response(response).await;
    assert_eq!(status, 202, "{body}");
    let id = body["deployment_id"].as_str().unwrap().to_owned();
    let snapshot = state.lock().unwrap().store().snapshot().unwrap();
    let deployment = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
    let hosts: Vec<_> = deployment
        .hosts
        .iter()
        .map(|h| (h.host_id.clone(), h.outcome.clone(), h.diagnostic.clone()))
        .collect();
    assert!(hosts.contains(&(a, "resolved".into(), None)), "{hosts:?}");
    assert!(
        hosts.contains(&(
            "host-b".into(),
            "refused".into(),
            Some("profile_not_published".into())
        )),
        "{hosts:?}"
    );
}

/// Two enrolled hosts for a group: each publishes its peer address and
/// declares `engine_groups` unless the test says otherwise. Returns the
/// registry router and the hosts' ids.
fn group_hosts(
    state: &Arc<Mutex<OwnedCoordinatorState>>,
    peers: [Option<&str>; 2],
    capable: [bool; 2],
) -> (axum::Router, Vec<String>) {
    let mut ids = Vec::new();
    for (index, (name, digest)) in [("host-a", 'e'), ("host-b", 'f')].into_iter().enumerate() {
        let id = publish_host(state, name, digest, json!({}));
        let owner = state.lock().unwrap();
        if let Some(peer) = peers[index] {
            let mut document: Value = serde_json::from_str(
                &owner
                    .store()
                    .host_publication(&id)
                    .unwrap()
                    .unwrap()
                    .config_json,
            )
            .unwrap();
            document["resource_policy"]["groups"] = json!({ "peer_address": peer });
            owner
                .store()
                .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
                    host_id: id.clone(),
                    config_json: document.to_string(),
                    boot_id: format!("boot-{name}"),
                    fingerprint: capyctl_config::remote_resources::policy_fingerprint(&document),
                    received_at_ms: 2000,
                })
                .unwrap();
        }
        let mut capabilities = vec!["heartbeats".to_owned()];
        if capable[index] {
            capabilities.push("engine_groups".into());
        }
        owner
            .store()
            .record_host_version(
                &id,
                &capyctl_store::host_versions::HostVersion {
                    binary_version: "0.2.0".into(),
                    compatibility: "supported".into(),
                    reason: String::new(),
                    capabilities,
                    recorded_at_ms: 2000,
                },
            )
            .unwrap();
        ids.push(id);
    }
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
        )),
    );
    (router, ids)
}

// T03 T14 / U7 / ADR 0040 §9: group previews resolve all members together.
#[tokio::test]
async fn a_registry_group_preview_checks_all_members_without_writing() {
    use capyctl_management::check::{self, PinFuture};
    let (_directory, state, config, _host) = fixture();
    let (_, ids) = group_hosts(&state, [Some("192.0.2.10"), Some("192.0.2.11")], [true; 2]);
    let before = state.lock().unwrap().store().deployment_count().unwrap();
    let sources = Arc::new(
        |_: &capyctl_store::managed_configuration::HostTarget, sources: Vec<String>| -> PinFuture {
            Box::pin(async move {
                Ok(sources
                    .into_iter()
                    .map(|source| capyctl_protocol::pb::PinnedSource {
                        pinned: source.clone(),
                        source,
                        weight_bytes: Some(1 << 30),
                        estimated: true,
                        error: String::new(),
                    })
                    .collect())
            })
        },
    );
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        check::router(
            Arc::new(SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap()),
            sources,
            None,
        ),
    );
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments/check",
            "group-check",
            json!({"config":group_config(config)}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = json_response(response).await;
    let hosts = body["hosts"].as_array().unwrap();
    assert_eq!(hosts.len(), 2, "{body}");
    for id in ids {
        let host = hosts.iter().find(|host| host["host_id"] == id).unwrap();
        assert_eq!(host["reason"], "no_observations", "{body}");
    }
    assert_eq!(
        state.lock().unwrap().store().deployment_count().unwrap(),
        before
    );
}

// T03 T14 / U7 / C1: the selected verdict and normalized document belong to one host.
#[tokio::test]
async fn preview_selects_the_fitting_hosts_pin() {
    use capyctl_controller::coordinator::{
        CoordinatorError, CoordinatorOptions, ObservationFuture, ServiceObservation,
    };
    use capyctl_management::check::{self, PinFuture};
    struct CurrentMemory;
    impl ServiceObservation for CurrentMemory {
        fn observe(&self, host: String) -> ObservationFuture {
            Box::pin(async move {
                Ok(vec![capyctl_domain::resources::MemoryObservation {
                    domain: capyctl_config::remote_resources::ledger_key(
                        &host, "domain", "unified",
                    ),
                    capacity_bytes: 1 << 40,
                    available_bytes: 1 << 40,
                    sampled_at_ms: 1000,
                    outside_processes: None,
                }])
            })
        }
    }
    let (_directory, state, _, _) = fixture();
    let a = publish_host(&state, "host-a", 'e', json!({}));
    let b = publish_host(&state, "host-b", 'f', json!({}));
    let first = std::cmp::min(a, b);
    let worker = capyctl_testkit::spawn_fake_coordinator(
        state.clone(),
        Arc::new(CurrentMemory),
        Arc::new(|| Ok::<_, CoordinatorError>(1000)),
        CoordinatorOptions::default(),
    )
    .unwrap();
    let sources = Arc::new(
        move |host: &capyctl_store::managed_configuration::HostTarget,
              sources: Vec<String>|
              -> PinFuture {
            let first = host.host_id == first;
            Box::pin(async move {
                Ok(sources
                    .into_iter()
                    .map(|source| capyctl_protocol::pb::PinnedSource {
                        source,
                        pinned: format!(
                            "org/model@{}",
                            if first {
                                "a".repeat(40)
                            } else {
                                "b".repeat(40)
                            }
                        ),
                        weight_bytes: Some(if first { 1 << 50 } else { 1 << 30 }),
                        estimated: true,
                        error: String::new(),
                    })
                    .collect())
            })
        },
    );
    let configuration = Arc::new(SharedConfigurationSource::from_registry(state, "owner").unwrap());
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        check::router(configuration, sources, Some(worker.commands())),
    );
    let response = router.oneshot(request("POST", "/management/v1/deployments/check", "pins-check", json!({"config":{
        "name":"preview","engine":"vllm","model":{"hf":"org/model"},"placement":{"hosts":["host-a","host-b"]}
    }}))).await.unwrap();
    assert_eq!(response.status(), 200);
    let body = json_response(response).await;
    assert_eq!(body["verdict"], "fits", "{body}");
    assert_eq!(
        body["config"]["model"]["source"]["revision"],
        "b".repeat(40),
        "{body}"
    );
    let selected = body["hosts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|host| host["verdict"] == "fits")
        .unwrap();
    assert_eq!(body["config"], selected["config"]);
}

/// The golden deployment as a TP 2 group headed by host B. It keeps the
/// golden `devices: [{id: gpu0}]`: one device per host (R20).
fn group_config(mut config: Value) -> Value {
    config.as_object_mut().unwrap().remove("host");
    config["topology"] = json!({"tensor_parallel": 2});
    config["placement"] = json!({"hosts": ["host-b", "host-a"]});
    config
}

async fn deploy(router: &axum::Router, key: &str, config: &Value) -> (u16, Value) {
    let response = router
        .clone()
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            key,
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    let status = response.status().as_u16();
    (status, json_response(response).await)
}

/// ADR 0028 §2, §5 (R19 removed): a valid group deploy is accepted and stored,
/// resolved on every named host with the head's resolution canonical.
// T03 T14
#[tokio::test]
async fn a_registry_group_deploy_is_accepted_and_stored() {
    let (_directory, state, config, _host) = fixture();
    let (router, ids) = group_hosts(&state, [Some("192.0.2.10"), Some("192.0.2.11")], [true; 2]);
    let config = group_config(config);
    let (status, body) = deploy(&router, "group", &config).await;
    assert_eq!(status, 202, "{body}");
    let id = body["deployment_id"].as_str().unwrap().to_owned();
    {
        let owner = state.lock().unwrap();
        let snapshot = owner.store().snapshot().unwrap();
        let deployment = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
        let mut hosts: Vec<_> = deployment
            .hosts
            .iter()
            .map(|h| (h.host_id.clone(), h.outcome.clone()))
            .collect();
        hosts.sort();
        let mut expected: Vec<_> = ids
            .iter()
            .map(|id| (id.clone(), "resolved".into()))
            .collect();
        expected.sort();
        assert_eq!(hosts, expected);
        let effective = owner.store().effective_configuration(&id).unwrap().unwrap();
        assert_eq!(
            effective.effective["host"]["name"], ids[1],
            "the head is canonical"
        );
    }
    // An exact retry is answered from its receipt.
    let (status, retried) = deploy(&router, "group", &config).await;
    assert_eq!(status, 202, "{retried}");
    assert_eq!(retried["deployment_id"], body["deployment_id"]);
}

/// ADR 0028 §2, spec §16 (T34): a named host that does not declare
/// `engine_groups` refuses the group at deploy; nothing is stored.
// T14 T34
#[tokio::test]
async fn a_group_naming_a_host_without_engine_groups_is_refused() {
    let (_directory, state, config, _host) = fixture();
    let (router, _) = group_hosts(
        &state,
        [Some("192.0.2.10"), Some("192.0.2.11")],
        [true, false],
    );
    let (status, body) = deploy(&router, "group", &group_config(config)).await;
    assert_eq!(status, 400, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("host_capability_missing:engine_groups"),
        "{message}"
    );
    assert!(message.contains("host-b"), "{message}");
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 0);
}

/// ADR 0028 §3: a named host without a peer address cannot be in a group.
// T14
#[tokio::test]
async fn a_group_naming_a_host_without_a_peer_address_is_refused() {
    let (_directory, state, config, _host) = fixture();
    let (router, _) = group_hosts(&state, [Some("192.0.2.10"), None], [true; 2]);
    let (status, body) = deploy(&router, "group", &group_config(config)).await;
    assert_eq!(status, 400, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("peer_address_missing"), "{message}");
    assert!(message.contains("host-b"), "{message}");
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 0);
}

/// ADR 0028 §2: the profile must resolve on every named host; one host
/// lacking it refuses the group (`group_profile_mismatch`) instead of being
/// recorded refused beside the others.
// T14
#[tokio::test]
async fn a_group_whose_profile_one_named_host_lacks_is_refused() {
    let (_directory, state, config, _host) = fixture();
    let (router, ids) = group_hosts(&state, [Some("192.0.2.10"), Some("192.0.2.11")], [true; 2]);
    {
        let owner = state.lock().unwrap();
        let mut document: Value = serde_json::from_str(
            &owner
                .store()
                .host_publication(&ids[0])
                .unwrap()
                .unwrap()
                .config_json,
        )
        .unwrap();
        let profile = document["runtime_profiles"]["local"].take();
        document["runtime_profiles"] = json!({ "sglang": profile });
        owner
            .store()
            .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
                host_id: ids[0].clone(),
                config_json: document.to_string(),
                boot_id: "boot-again".into(),
                fingerprint: capyctl_config::remote_resources::policy_fingerprint(&document),
                received_at_ms: 3000,
            })
            .unwrap();
    }
    let (status, body) = deploy(&router, "group", &group_config(config)).await;
    assert_eq!(status, 400, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("group_profile_mismatch"), "{message}");
    assert!(message.contains("host-a"), "{message}");
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 0);
}

/// ADR 0028 §2: standalone (the embedded host) is one host; a group is refused.
/// ADR 0035 §1: a group names two or more hosts; a topology without them is
/// one host's GPUs, not a group.
// T03 T14 T46
#[tokio::test]
async fn an_embedded_group_deploy_is_refused_group_placement_required() {
    let (_directory, state, mut config, host) = fixture();
    let router = app(state.clone(), host);
    config.as_object_mut().unwrap().remove("host");
    config.as_object_mut().unwrap().remove("devices");
    config["topology"] = json!({"tensor_parallel": 2});
    config["placement"] = json!({"hosts": ["host-a", "host-b"]});
    let response = router
        .oneshot(request(
            "POST",
            "/management/v1/deployments",
            "embedded-group",
            json!({"config":config,"activate":false}),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body = json_response(response).await;
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("group_placement_required"),
        "{body}"
    );
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 0);
}

/// Two enrolled hosts whose `local` profile is SGLang 0.5.22, which serves
/// decision models (ADR 0030 §6); only those `capable` declare `decisions`.
fn decisions_hosts(
    state: &Arc<Mutex<OwnedCoordinatorState>>,
    capable: [bool; 2],
) -> (axum::Router, Vec<String>) {
    let mut ids = Vec::new();
    for (index, (name, digest)) in [("host-a", 'e'), ("host-b", 'f')].into_iter().enumerate() {
        let id = publish_host(state, name, digest, json!({}));
        let owner = state.lock().unwrap();
        let mut document: Value = serde_json::from_str(
            &owner
                .store()
                .host_publication(&id)
                .unwrap()
                .unwrap()
                .config_json,
        )
        .unwrap();
        let profile = &mut document["runtime_profiles"]["local"];
        profile["engine"] = "sglang".into();
        profile["build_fingerprint"] = "0.5.22".into();
        profile["security"]["admin_credential_ref"] = "secret://admin-key".into();
        profile["args"] = json!([]);
        owner
            .store()
            .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
                host_id: id.clone(),
                config_json: document.to_string(),
                boot_id: format!("boot-{name}"),
                fingerprint: capyctl_config::remote_resources::policy_fingerprint(&document),
                received_at_ms: 2000,
            })
            .unwrap();
        let mut capabilities = vec!["heartbeats".to_owned()];
        if capable[index] {
            capabilities.push("decisions".into());
        }
        owner
            .store()
            .record_host_version(
                &id,
                &capyctl_store::host_versions::HostVersion {
                    binary_version: "0.1.5".into(),
                    compatibility: "supported".into(),
                    reason: String::new(),
                    capabilities,
                    recorded_at_ms: 2000,
                },
            )
            .unwrap();
        ids.push(id);
    }
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
        )),
    );
    (router, ids)
}

/// The golden deployment serving decision models, on `hosts`.
fn decisions_config(mut config: Value, hosts: &[&str]) -> Value {
    config["api"] = "decisions".into();
    config.as_object_mut().unwrap().remove("residency");
    config["placement"] = json!({ "hosts": hosts });
    config["devices"] = json!([{"sharing": "shared"}]);
    for phase in ["cold", "ready", "parking", "wake"] {
        config["resources"][phase]["devices"] = json!([{"sharing": "shared"}]);
    }
    config
}

/// ADR 0030 §1 (ADR 0017): a host that does not declare `decisions` is never
/// a candidate for a decisions deployment: among several allowed hosts it is
/// recorded refused with the typed reason, and named alone it refuses the
/// deploy, storing nothing.
// T43 T34
#[tokio::test]
async fn a_host_without_decisions_never_takes_a_decisions_deployment() {
    let (_directory, state, config, _host) = fixture();
    let (router, ids) = decisions_hosts(&state, [false, true]);
    let (status, body) = deploy(
        &router,
        "both",
        &decisions_config(config.clone(), &["host-a", "host-b"]),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let id = body["deployment_id"].as_str().unwrap().to_owned();
    let snapshot = state.lock().unwrap().store().snapshot().unwrap();
    let deployment = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
    let hosts: Vec<_> = deployment
        .hosts
        .iter()
        .map(|h| (h.host_id.clone(), h.outcome.clone(), h.diagnostic.clone()))
        .collect();
    assert!(
        hosts.contains(&(
            "host-a".into(),
            "refused".into(),
            Some("host_capability_missing:decisions".into())
        )),
        "{hosts:?}"
    );
    assert!(
        hosts.contains(&(ids[1].clone(), "resolved".into(), None)),
        "{hosts:?}"
    );

    let (status, body) = deploy(&router, "alone", &decisions_config(config, &["host-a"])).await;
    assert_eq!(status, 400, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("host_capability_missing:decisions"),
        "{message}"
    );
    assert!(message.contains("host-a"), "{message}");
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 1);
}

/// Two enrolled hosts publishing one chat custom engine as `local` (its
/// manifest renders `{api_key}` into an argument under an arbitrary option
/// name); each declares `custom_engines` when `capable` says so.
fn custom_hosts(
    state: &Arc<Mutex<OwnedCoordinatorState>>,
    capable: [bool; 2],
) -> (axum::Router, Vec<String>) {
    use capyctl_config::custom::{CustomManifest, CustomProfile};
    use capyctl_config::registration::{custom_profile_document, CustomProfileSpec};
    let manifest = CustomManifest::from_value(json!({
        "kind": "custom_engine",
        "schema_version": 1,
        "api": "chat",
        "version": "2.2.0",
        "args": ["--host", "{host}", "--port", "{port}", "--model", "{model_dir}", "--sesame", "{api_key}"],
        "env": {"SERVE_THREADS": "4"},
        "health": "/health",
    }))
    .unwrap();
    let mut profile = custom_profile_document(&CustomProfileSpec {
        executable: "/opt/serve/bin/serve".into(),
        custom: CustomProfile::new(manifest),
        installation_drift: capyctl_config::effective::InstallationDrift::Warn,
        env: [("SERVE_MODE".to_owned(), "zq-profile-value".to_owned())].into(),
        approved_env: vec![],
    });
    profile["revision"] = 7.into();
    let mut ids = Vec::new();
    for (index, (name, digest)) in [("host-a", 'e'), ("host-b", 'f')].into_iter().enumerate() {
        let id = publish_host(state, name, digest, json!({}));
        let owner = state.lock().unwrap();
        let mut document: Value = serde_json::from_str(
            &owner
                .store()
                .host_publication(&id)
                .unwrap()
                .unwrap()
                .config_json,
        )
        .unwrap();
        document["runtime_profiles"]["local"] = profile.clone();
        owner
            .store()
            .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
                host_id: id.clone(),
                config_json: document.to_string(),
                boot_id: format!("boot-{name}"),
                fingerprint: capyctl_config::remote_resources::policy_fingerprint(&document),
                received_at_ms: 2000,
            })
            .unwrap();
        let mut capabilities = vec!["heartbeats".to_owned(), "decisions".to_owned()];
        if capable[index] {
            capabilities.push("custom_engines".into());
        }
        owner
            .store()
            .record_host_version(
                &id,
                &capyctl_store::host_versions::HostVersion {
                    binary_version: "0.1.6".into(),
                    compatibility: "supported".into(),
                    reason: String::new(),
                    capabilities,
                    recorded_at_ms: 2000,
                },
            )
            .unwrap();
        ids.push(id);
    }
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
        )),
    );
    (router, ids)
}

/// The golden deployment on the custom engine, on `hosts`: declared
/// resources, no residency (restart_only) and no typed engine setting.
fn custom_config(mut config: Value, hosts: &[&str]) -> Value {
    let object = config.as_object_mut().unwrap();
    object.remove("residency");
    object.remove("engine_config");
    config["placement"] = json!({ "hosts": hosts });
    config["devices"] = json!([{"sharing": "shared"}]);
    for phase in ["cold", "ready", "parking", "wake"] {
        config["resources"][phase]["devices"] = json!([{"sharing": "shared"}]);
    }
    config
}

/// ADR 0031 §9 (ADR 0017): a host that does not declare `custom_engines` is
/// never a candidate for a deployment on a custom engine: among several
/// allowed hosts it is recorded refused with the typed reason, and named
/// alone it refuses the deploy, storing nothing. ADR 0031 §8: the effective
/// configuration the server shows carries the manifest (executable, argument
/// template, API, idle signal) and the environment names with their sources,
/// and never an environment value.
// T44 T34 T37
#[tokio::test]
async fn a_host_without_custom_engines_never_takes_a_custom_deployment() {
    let (_directory, state, config, _host) = fixture();
    let (router, ids) = custom_hosts(&state, [false, true]);
    let (status, body) = deploy(
        &router,
        "both",
        &custom_config(config.clone(), &["host-a", "host-b"]),
    )
    .await;
    assert_eq!(status, 202, "{body}");
    let id = body["deployment_id"].as_str().unwrap().to_owned();
    let snapshot = state.lock().unwrap().store().snapshot().unwrap();
    let deployment = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
    let hosts: Vec<_> = deployment
        .hosts
        .iter()
        .map(|h| (h.host_id.clone(), h.outcome.clone(), h.diagnostic.clone()))
        .collect();
    assert!(
        hosts.contains(&(
            "host-a".into(),
            "refused".into(),
            Some("host_capability_missing:custom_engines".into())
        )),
        "{hosts:?}"
    );
    assert!(
        hosts.contains(&(ids[1].clone(), "resolved".into(), None)),
        "{hosts:?}"
    );

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/management/v1/deployments/{id}/effective-config"))
                .header("authorization", format!("Bearer {MANAGEMENT}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let view = json_response(response).await;
    assert!(!view.to_string().contains("zq-profile-value"), "{view}");
    let effective = &view["effective"];
    assert_eq!(effective["profile"]["engine"], "custom", "{view}");
    assert_eq!(effective["profile"]["executable"], "/opt/serve/bin/serve");
    let manifest = &effective["profile"]["custom"]["manifest"];
    assert_eq!(manifest["api"], "chat", "{view}");
    assert_eq!(manifest["args"][1], "{host}", "{view}");
    assert_eq!(manifest["health"], "/health", "{view}");
    assert_eq!(
        effective["engine_env"]["vars"]["SERVE_THREADS"][1], "manifest",
        "{view}"
    );
    assert_eq!(
        effective["engine_env"]["vars"]["SERVE_MODE"],
        json!(["<redacted>", "profile"]),
        "{view}"
    );

    let (status, body) = deploy(&router, "alone", &custom_config(config, &["host-a"])).await;
    assert_eq!(status, 400, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("host_capability_missing:custom_engines"),
        "{message}"
    );
    assert!(message.contains("host-a"), "{message}");
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 1);
}

/// Two enrolled hosts publishing one TensorFold native 1.0.0 profile as
/// `local` (ADR 0039 §1, §2); each declares `tensorfold_native` when
/// `capable` says so.
fn native_hosts(
    state: &Arc<Mutex<OwnedCoordinatorState>>,
    capable: [bool; 2],
) -> (axum::Router, Vec<String>) {
    let profile = json!({
        "engine": "tensorfold",
        "line": "native",
        "native": {"families": {"nemotron_h": ["mlx-q4g64"]}, "checksums_verified": true},
        "revision": 7,
        "executable": "/opt/tensorfold-1.0.0/bin/tensorfold-native",
        "build_fingerprint": "1.0.0",
        "args": [],
        "env": {},
        "security": {
            "deep_park": "disabled",
            "trust_remote_code": false,
            "credential_ref": "secret://engine-key",
            "admin_credential_ref": "secret://admin-key",
        },
        "log_policy": {"max_file_bytes": "16MiB", "retained_files": 3},
    });
    let mut ids = Vec::new();
    for (index, (name, digest)) in [("host-a", 'e'), ("host-b", 'f')].into_iter().enumerate() {
        let id = publish_host(state, name, digest, json!({}));
        let owner = state.lock().unwrap();
        let mut document: Value = serde_json::from_str(
            &owner
                .store()
                .host_publication(&id)
                .unwrap()
                .unwrap()
                .config_json,
        )
        .unwrap();
        document["runtime_profiles"]["local"] = profile.clone();
        owner
            .store()
            .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
                host_id: id.clone(),
                config_json: document.to_string(),
                boot_id: format!("boot-{name}"),
                fingerprint: capyctl_config::remote_resources::policy_fingerprint(&document),
                received_at_ms: 2000,
            })
            .unwrap();
        let mut capabilities = vec!["heartbeats".to_owned()];
        if capable[index] {
            capabilities.push("tensorfold_native".into());
        }
        owner
            .store()
            .record_host_version(
                &id,
                &capyctl_store::host_versions::HostVersion {
                    binary_version: "0.2.0".into(),
                    compatibility: "supported".into(),
                    reason: String::new(),
                    capabilities,
                    recorded_at_ms: 2000,
                },
            )
            .unwrap();
        ids.push(id);
    }
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
        )),
    );
    (router, ids)
}

/// ADR 0039 §15 (ADR 0017): a host that does not declare `tensorfold_native`
/// is never a candidate for a deployment on a TensorFold native profile:
/// among several allowed hosts it is recorded refused with the typed reason,
/// and named alone it refuses the deploy, storing nothing; so an older agent
/// never renders a native installation with the 0.6 command.
// T41 T37
#[tokio::test]
async fn a_host_without_tensorfold_native_never_takes_a_native_deployment() {
    let (_directory, state, config, _host) = fixture();
    let (router, ids) = native_hosts(&state, [false, true]);
    let native = |hosts: &[&str]| {
        let mut config = custom_config(config.clone(), hosts);
        config["engine_config"] = json!({"context_length": 8192});
        config
    };
    let (status, body) = deploy(&router, "both", &native(&["host-a", "host-b"])).await;
    assert_eq!(status, 202, "{body}");
    let id = body["deployment_id"].as_str().unwrap().to_owned();
    let snapshot = state.lock().unwrap().store().snapshot().unwrap();
    let deployment = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
    let hosts: Vec<_> = deployment
        .hosts
        .iter()
        .map(|h| (h.host_id.clone(), h.outcome.clone(), h.diagnostic.clone()))
        .collect();
    assert!(
        hosts.contains(&(
            "host-a".into(),
            "refused".into(),
            Some("host_capability_missing:tensorfold_native".into())
        )),
        "{hosts:?}"
    );
    assert!(
        hosts.contains(&(ids[1].clone(), "resolved".into(), None)),
        "{hosts:?}"
    );

    let (status, body) = deploy(&router, "alone", &native(&["host-a"])).await;
    assert_eq!(status, 400, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("host_capability_missing:tensorfold_native"),
        "{message}"
    );
    assert!(message.contains("host-a"), "{message}");
    assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 1);
}

/// Two enrolled hosts whose `local` profile is vLLM 0.32.0 with LMCache
/// 0.5.6 registered (ADR 0033 §§1, 2); each publishes `settings[i]` at its
/// document's root (its `lmcache`, its `retention`) and declares
/// `capabilities[i]`.
fn lmcache_hosts(
    state: &Arc<Mutex<OwnedCoordinatorState>>,
    settings: [Value; 2],
    capabilities: [&[&str]; 2],
) -> (axum::Router, Vec<String>) {
    let mut ids = Vec::new();
    for (index, (name, digest)) in [("host-a", 'e'), ("host-b", 'f')].into_iter().enumerate() {
        let id = publish_host(state, name, digest, json!({}));
        let owner = state.lock().unwrap();
        let mut document: Value = serde_json::from_str(
            &owner
                .store()
                .host_publication(&id)
                .unwrap()
                .unwrap()
                .config_json,
        )
        .unwrap();
        let profile = &mut document["runtime_profiles"]["local"];
        profile["build_fingerprint"] = "0.32.0".into();
        profile["lmcache"] =
            json!({"version": "0.5.6", "digest": format!("sha256:{}", "0".repeat(64))});
        for (key, value) in settings[index].as_object().unwrap() {
            document[key] = value.clone();
        }
        owner
            .store()
            .publish_host_configuration(&capyctl_store::host_publication::HostPublication {
                host_id: id.clone(),
                config_json: document.to_string(),
                boot_id: format!("boot-{name}"),
                fingerprint: capyctl_config::remote_resources::policy_fingerprint(&document),
                received_at_ms: 2000,
            })
            .unwrap();
        owner
            .store()
            .record_host_version(
                &id,
                &capyctl_store::host_versions::HostVersion {
                    binary_version: "0.1.7".into(),
                    compatibility: "supported".into(),
                    reason: String::new(),
                    capabilities: capabilities[index]
                        .iter()
                        .map(|c| (*c).to_owned())
                        .collect(),
                    recorded_at_ms: 2000,
                },
            )
            .unwrap();
        ids.push(id);
    }
    let router = support::composed(
        ManagementCredentials::from_trusted_resolver(MANAGEMENT, INFERENCE).unwrap(),
        configuration_router(Arc::new(
            SharedConfigurationSource::from_registry(state.clone(), "owner").unwrap(),
        )),
    );
    (router, ids)
}

/// The golden deployment, restart only, with `fields` at its root, on `hosts`.
fn lmcache_config(mut config: Value, fields: Value, hosts: &[&str]) -> Value {
    config["residency"] = "restart_only".into();
    for (key, value) in fields.as_object().unwrap() {
        config[key] = value.clone();
    }
    config["placement"] = json!({ "hosts": hosts });
    config["devices"] = json!([{"sharing": "shared"}]);
    for phase in ["cold", "ready", "parking", "wake"] {
        config["resources"][phase]["devices"] = json!([{"sharing": "shared"}]);
    }
    config
}

/// ADR 0033 §§9, 10, 13, 14: the registry refuses each host LMCache cannot
/// run on, before anything is sent, with the typed code: among several
/// allowed hosts it is recorded refused and the others take the deployment;
/// named alone it refuses the deploy (`invalid_config` carrying the code,
/// exit 5 in the CLI), storing nothing.
// T45 T36 T34
#[tokio::test]
async fn the_registry_refuses_each_host_lmcache_cannot_run_on() {
    let current: &[&str] = &["heartbeats", "lmcache", "retention"];
    let older: &[&str] = &["heartbeats"];
    let required = json!({"lmcache": "required"});
    for (settings, capabilities, fields, code) in [
        (
            json!({"lmcache": "off"}),
            current,
            &required,
            "lmcache_unavailable:host_off",
        ),
        (
            json!({"retention": "zero"}),
            current,
            &required,
            "retention_zero:lmcache",
        ),
        (
            json!({}),
            older,
            &required,
            "host_capability_missing:lmcache",
        ),
        (
            json!({}),
            older,
            &json!({"retention": "zero"}),
            "host_capability_missing:retention",
        ),
    ] {
        let (_directory, state, config, _host) = fixture();
        let (router, ids) = lmcache_hosts(&state, [settings, json!({})], [capabilities, current]);
        let (status, body) = deploy(
            &router,
            "both",
            &lmcache_config(config.clone(), fields.clone(), &["host-a", "host-b"]),
        )
        .await;
        assert_eq!(status, 202, "{code}: {body}");
        let id = body["deployment_id"].as_str().unwrap().to_owned();
        let snapshot = state.lock().unwrap().store().snapshot().unwrap();
        let deployment = snapshot.deployments.iter().find(|d| d.id == id).unwrap();
        let hosts: Vec<_> = deployment
            .hosts
            .iter()
            .map(|h| (h.host_id.clone(), h.outcome.clone(), h.diagnostic.clone()))
            .collect();
        assert!(
            hosts.contains(&("host-a".into(), "refused".into(), Some(code.into()))),
            "{code}: {hosts:?}"
        );
        assert!(
            hosts.contains(&(ids[1].clone(), "resolved".into(), None)),
            "{code}: {hosts:?}"
        );

        let (status, body) = deploy(
            &router,
            "alone",
            &lmcache_config(config, fields.clone(), &["host-a"]),
        )
        .await;
        assert_eq!(status, 400, "{code}: {body}");
        assert_eq!(body["error"]["code"], "invalid_config", "{body}");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains(&format!("{code}: ")), "{message}");
        assert_eq!(state.lock().unwrap().store().deployment_count().unwrap(), 1);
    }
}
