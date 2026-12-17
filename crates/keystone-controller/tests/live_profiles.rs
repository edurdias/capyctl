//! ADR 0018 §3: live re-publication of a host's runtime profiles over a real
//! mTLS control session. CPU-only transport tests: nothing here qualifies a
//! native engine.

use keystone_agent::{
    enrollment::{JoinInvitation, PendingEnrollment},
    identity::{CertificateAuthority, HostKey},
    identity_storage::IdentityDirectory,
};
use keystone_controller::{
    agent_sessions::AgentSessions, enrollment::EnrollmentAuthority,
    ownership::SharedCoordinatorState, OwnedCoordinatorState,
};
use keystone_protocol::{
    capabilities,
    pb::{
        self, agent_control_client::AgentControlClient, agent_control_server::AgentControlServer,
        agent_to_server, bootstrap_server::Bootstrap, server_to_agent,
    },
    version::BINARY_VERSION,
};
use serde_json::{json, Value};
use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};

fn now() -> i64 {
    keystone_protocol::now_unix_ms() / 1000
}

fn directory() -> tempfile::TempDir {
    let d = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// An approved host preparation with one SGLang runtime profile.
fn prepared_document() -> Value {
    let text = include_str!("../../keystone-config/tests/fixtures/effective-sglang-golden.json");
    let mut host = serde_json::from_str::<Value>(text).unwrap()["input"]["host"].clone();
    host["state_dir"] = json!("/home/operator/.local/state/keystone");
    host["identity_dir"] = json!("/home/operator/.local/state/keystone/identity");
    fit_to_host(&mut host["resource_policy"]["domains"]["unified"]);
    host
}

fn prepared_document_at(root: &std::path::Path) -> Value {
    let mut host = prepared_document();
    host["state_dir"] = json!(root.join("state"));
    host["identity_dir"] = json!(root.join("state/identity"));
    host
}

/// The agent reports real host memory; shrink the policy to fit a small runner.
fn fit_to_host(domain: &mut Value) {
    let bytes = |v: &Value| keystone_config::effective::parse_bytes(v.as_str().unwrap()).unwrap();
    let capacity = keystone_agent::memory::read_host_memory()
        .unwrap()
        .memory
        .capacity_bytes as f64;
    let needed = (bytes(&domain["managed_limit"]) + bytes(&domain["free_reserve"])) as f64;
    let scale = (capacity / 2.0 / needed).min(1.0);
    for field in [
        "managed_limit",
        "free_reserve",
        "parked_limit",
        "host_kv_limit",
    ] {
        let mib = (bytes(&domain[field]) as f64 * scale) as i64 >> 20;
        domain[field] = json!(format!("{mib}MiB"));
    }
}

/// The inventory a prepared host reports.
fn inventory(host: &str) -> pb::ReportInventory {
    inventory_document(host, &prepared_document())
}

fn inventory_document(host: &str, document: &Value) -> pb::ReportInventory {
    let config = keystone_config::remote_roles::HostConfig::parse(&document.to_string()).unwrap();
    let now = keystone_protocol::now_unix_ms();
    pb::ReportInventory {
        domains: vec![pb::DomainObservation {
            domain_id: "unified".into(),
            kind: "system".into(),
            observed_bytes: 100 << 30,
            observed_at_unix: now / 1000,
            capacity_bytes: 128 << 30,
            available_bytes: 100 << 30,
            observed_at_unix_ms: now,
            ..Default::default()
        }],
        profiles: config
            .profiles
            .iter()
            .map(|(name, profile)| pb::RuntimeProfileStatus {
                name: name.clone(),
                build_fingerprint: profile["build_fingerprint"]
                    .as_str()
                    .unwrap_or("unknown")
                    .into(),
                eligibility: "unknown".into(),
                ..Default::default()
            })
            .collect(),
        approved_host_config_json: config.document.to_string(),
        host_boot_id: "boot".into(),
        policy_fingerprint: keystone_config::remote_resources::policy_fingerprint(&config.document),
        envelope: Some(pb::Envelope {
            host_id: host.into(),
            protocol_version: keystone_protocol::PROTOCOL_VERSION.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

struct Harness {
    state: SharedCoordinatorState,
    authority: Arc<EnrollmentAuthority>,
    sessions: Arc<AgentSessions>,
    identity: PendingEnrollment,
    host: String,
    server: tokio::task::JoinHandle<()>,
    dirs: (tempfile::TempDir, tempfile::TempDir),
}

async fn enrolled() -> Harness {
    let state_dir = directory();
    let state = Arc::new(Mutex::new(
        OwnedCoordinatorState::open(state_dir.path()).unwrap(),
    ));
    let ca = CertificateAuthority::generate(now()).unwrap();
    let ca_pem = ca.certificate_pem().to_owned();
    let key = HostKey::generate().unwrap();
    let cert = ca.issue_server("localhost", &key, now()).unwrap();
    let authority = Arc::new(EnrollmentAuthority::new(state.clone(), ca));
    let sessions = AgentSessions::new(authority.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!(
        "https://localhost:{}",
        listener.local_addr().unwrap().port()
    );
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(cert.pem, key.private_key_pem()))
        .client_ca_root(Certificate::from_pem(&ca_pem));
    let service = AgentControlServer::from_arc(sessions.clone());
    let server = tokio::spawn(async move {
        let _ = Server::builder()
            .tls_config(tls)
            .unwrap()
            .add_service(service)
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await;
    });
    let storage_dir = directory();
    let storage = IdentityDirectory::open(storage_dir.path()).unwrap();
    let invite = authority.invite("spark", 300, now()).unwrap();
    let invitation = JoinInvitation {
        version: 1,
        server_address: address.clone(),
        control_address: address,
        server_ca: ca_pem,
        invitation_id: invite.id,
        invitation_secret: invite.secret,
        host_name: invite.host_name,
        expires_unix: invite.expires_unix,
        recover_host_id: None,
    };
    let mut identity = PendingEnrollment::prepare(&storage, &invitation).unwrap();
    let request = identity.request(&invitation).unwrap();
    let certificate = Bootstrap::enroll(authority.as_ref(), tonic::Request::new(request))
        .await
        .unwrap()
        .into_inner();
    let host = identity
        .accept_certificate(&storage, certificate, now())
        .unwrap();
    Harness {
        state,
        authority,
        sessions,
        identity,
        host,
        server,
        dirs: (state_dir, storage_dir),
    }
}

type Opened = (
    tokio::sync::mpsc::Sender<pb::AgentToServer>,
    tonic::Streaming<pb::ServerToAgent>,
);

impl Harness {
    /// Open a control session as a host declaring `version` and
    /// `capabilities`. `Err` is the controller's refusal of the session.
    async fn open(
        &self,
        version: &str,
        capabilities: Vec<String>,
    ) -> Result<Opened, Box<tonic::Status>> {
        let channel = self
            .identity
            .control_endpoint(now())
            .unwrap()
            .connect()
            .await
            .unwrap();
        let (send, recv) = tokio::sync::mpsc::channel(64);
        send.send(pb::AgentToServer {
            msg: Some(agent_to_server::Msg::Connect(pb::Connect {
                host_id: self.host.clone(),
                protocol_version: keystone_protocol::PROTOCOL_VERSION.into(),
                binary_version: version.into(),
                capabilities,
                ..Default::default()
            })),
        })
        .await
        .unwrap();
        let stream = AgentControlClient::new(channel)
            .session(ReceiverStream::new(recv))
            .await
            .map_err(Box::new)?
            .into_inner();
        Ok((send, stream))
    }

    /// As `open`, then publish a prepared inventory and reconcile.
    async fn reconciled(&self, version: &str, capabilities: Vec<String>) -> Opened {
        let body_limits = capabilities
            .iter()
            .any(|c| c == capabilities::INFERENCE_BODY_LIMITS);
        let (send, mut stream) = self
            .open(version, capabilities)
            .await
            .expect("session accepted");
        send.send(pb::AgentToServer {
            msg: Some(agent_to_server::Msg::ReportInventory(inventory(&self.host))),
        })
        .await
        .unwrap();
        send.send(pb::AgentToServer {
            msg: Some(agent_to_server::Msg::ReconcileHistory(
                pb::ReconcileHistory {
                    records: vec![],
                    complete: true,
                },
            )),
        })
        .await
        .unwrap();
        match stream.message().await.unwrap().unwrap().msg {
            Some(server_to_agent::Msg::SessionReady(_)) => {}
            other => panic!("expected SessionReady, got {other:?}"),
        }
        // T19 T47: retain the current protocol's body-limit handshake.
        if body_limits {
            let Some(server_to_agent::Msg::InferenceBodyLimits(limits)) =
                stream.message().await.unwrap().unwrap().msg
            else {
                panic!("expected body limits")
            };
            assert_eq!(limits.max_buffered_bytes_total, 64 << 20);
            send.send(pb::AgentToServer {
                msg: Some(agent_to_server::Msg::InferenceBodyLimitsApplied(limits)),
            })
            .await
            .unwrap();
        }
        (send, stream)
    }
}

fn all() -> Vec<String> {
    capabilities::agent_capabilities()
}

/// The prepared inventory with one more runtime profile, `vllm`.
fn with_vllm(host: &str) -> pb::ReportInventory {
    let mut inventory = inventory(host);
    let mut document: Value = serde_json::from_str(&inventory.approved_host_config_json).unwrap();
    document["runtime_profiles"]["vllm"] = keystone_config::registration::profile_document(
        &keystone_config::registration::ProfileSpec {
            engine: keystone_config::engine_policy::Engine::Vllm,
            executable: "/home/operator/venv/bin/vllm".into(),
            build_fingerprint: "0.29.0".into(),
            deep_park: true,
            installation_drift: keystone_config::effective::InstallationDrift::Warn,
            args: vec![],
            cuda_home: None,
            approved_options: vec![],
            approved_paths: vec![],
            env: Default::default(),
            approved_env: vec![],
            trust_remote_code: false,
            lmcache: None,
            line: Default::default(),
            native: None,
        },
    );
    inventory.approved_host_config_json = document.to_string();
    inventory.policy_fingerprint = keystone_config::remote_resources::policy_fingerprint(&document);
    inventory.profiles.push(pb::RuntimeProfileStatus {
        name: "vllm".into(),
        build_fingerprint: "0.29.0".into(),
        eligibility: "unknown".into(),
        ..Default::default()
    });
    inventory
}

fn publish(request_id: &str, inventory: pb::ReportInventory) -> pb::AgentToServer {
    pb::AgentToServer {
        msg: Some(agent_to_server::Msg::PublishProfiles(pb::PublishProfiles {
            request_id: request_id.into(),
            inventory: Some(inventory),
        })),
    }
}

// T07 T22 T34 T44: a manifest version is display text, not an identifier.
// The exact reported '+' version already passes on the 0.2.0 main line.
#[tokio::test]
async fn custom_build_metadata_survives_registration_and_session_publication() {
    for version in ["1.1.0-dev+0f72a8695+loopfix", "custom build", "café"] {
        let h = enrolled().await;
        let executable = h.dirs.1.path().join("custom-engine");
        std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let source = json!({
            "kind": "custom_engine", "schema_version": 1, "api": "chat",
            "version": version,
            "args": ["--host", "{host}", "--port", "{port}", "--model", "{model_dir}"]
        });
        let manifest = if version.is_ascii() {
            keystone_config::custom::CustomManifest::parse(&source.to_string()).unwrap()
        } else {
            // An already-registered manifest, not a new engine-add request.
            assert!(keystone_config::custom::CustomManifest::parse(&source.to_string()).is_err());
            keystone_config::custom::CustomManifest::from_value(source).unwrap()
        };
        let custom = keystone_config::registration::custom_profile_document(
            &keystone_config::registration::CustomProfileSpec {
                executable,
                custom: keystone_config::custom::CustomProfile::new(manifest),
                installation_drift: keystone_config::effective::InstallationDrift::Warn,
                env: Default::default(),
                approved_env: vec![],
            },
        );
        keystone_config::registration::check_profile("custom-build", &custom).unwrap();
        let base = with_vllm(&h.host);
        let mut document: Value = serde_json::from_str(&base.approved_host_config_json).unwrap();
        document["runtime_profiles"]["custom-build"] = custom;
        let mut report = inventory_document(&h.host, &document);
        let status = report
            .profiles
            .iter_mut()
            .find(|p| p.name == "custom-build")
            .unwrap();
        keystone_agent::installation::register_profile(
            &keystone_agent::installation::InstallationMeasurer::new(),
            &document["runtime_profiles"]["custom-build"],
            status,
        );
        assert_eq!(status.installation_version, version);
        assert_eq!(status.installation_state, "measured");
        assert_eq!(report.profiles.len(), 3);
        let own = keystone_protocol::version::Version::parse(BINARY_VERSION).unwrap();
        let n_minus_1 = format!("{}.{}.12", own.major, own.minor - 1);
        let host_version = if version.is_ascii() {
            BINARY_VERSION
        } else {
            n_minus_1.as_str()
        };
        let declared = all()
            .into_iter()
            .filter(|c| c != capabilities::INFERENCE_BODY_LIMITS)
            .collect();
        let (send, mut stream) = h.open(host_version, declared).await.unwrap();
        send.send(pb::AgentToServer {
            msg: Some(agent_to_server::Msg::ReportInventory(report.clone())),
        })
        .await
        .unwrap();
        send.send(pb::AgentToServer {
            msg: Some(agent_to_server::Msg::ReconcileHistory(
                pb::ReconcileHistory {
                    records: vec![],
                    complete: true,
                },
            )),
        })
        .await
        .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), stream.message())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .msg,
            Some(server_to_agent::Msg::SessionReady(_))
        ));
        send.send(publish("custom-version", report)).await.unwrap();
        let published = verdict(&mut stream).await;
        assert!(published.accepted, "{}", published.reason);
        let view = h.sessions.inspect(&h.host).unwrap();
        assert!(view.online && view.reconciled);
        assert_eq!(view.profiles.len(), 3);
        assert_eq!(
            view.profiles
                .iter()
                .find(|p| p.name == "custom-build")
                .unwrap()
                .build_fingerprint,
            version
        );
        assert!(h
            .state
            .lock()
            .unwrap()
            .store()
            .host_publication(&h.host)
            .unwrap()
            .is_some());
        h.server.abort();
    }
}

async fn verdict(stream: &mut tonic::Streaming<pb::ServerToAgent>) -> pb::ProfilesPublished {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), stream.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .msg
        {
            Some(server_to_agent::Msg::ProfilesPublished(v)) => return v,
            Some(server_to_agent::Msg::Heartbeat(_)) => continue,
            other => panic!("expected ProfilesPublished, got {other:?}"),
        }
    }
}

// T34: the server tells a host it can take live profile updates.
#[tokio::test]
async fn session_ready_advertises_live_profile_update() {
    let h = enrolled().await;
    let (send, mut stream) = h.open(BINARY_VERSION, all()).await.unwrap();
    send.send(pb::AgentToServer {
        msg: Some(agent_to_server::Msg::ReportInventory(inventory(&h.host))),
    })
    .await
    .unwrap();
    send.send(pb::AgentToServer {
        msg: Some(agent_to_server::Msg::ReconcileHistory(
            pb::ReconcileHistory {
                records: vec![],
                complete: true,
            },
        )),
    })
    .await
    .unwrap();
    match stream.message().await.unwrap().unwrap().msg {
        Some(server_to_agent::Msg::SessionReady(ready)) => {
            assert!(ready
                .capabilities
                .contains(&capabilities::LIVE_PROFILE_UPDATE.to_owned()));
        }
        other => panic!("{other:?}"),
    }
    h.server.abort();
}

// Optional diagnostics from older hosts must not deny attach, refresh, or
// live publication, and no unsafe text may reach the session view.
#[tokio::test]
async fn invalid_optional_diagnostics_do_not_interrupt_the_control_session() {
    fn diagnose(report: &mut pb::ReportInventory, observed: i64) {
        let domain = &mut report.domains[0];
        domain.observed_bytes = observed;
        domain.memory_source = "cgroup_v2:/legacy\u{200b}path".into();
        domain.outside_processes = vec![pb::OutsideProcess {
            pid: 42,
            name: Some("legacy\u{a0}process".into()),
            bytes: 4096,
            ..Default::default()
        }];
    }
    let h = enrolled().await;
    let (send, mut stream) = h
        .open(
            BINARY_VERSION,
            vec![capabilities::LIVE_PROFILE_UPDATE.into()],
        )
        .await
        .unwrap();
    let mut startup = inventory(&h.host);
    diagnose(&mut startup, 100 << 30);
    send.send(pb::AgentToServer {
        msg: Some(agent_to_server::Msg::ReportInventory(startup)),
    })
    .await
    .unwrap();
    send.send(pb::AgentToServer {
        msg: Some(agent_to_server::Msg::ReconcileHistory(
            pb::ReconcileHistory {
                complete: true,
                ..Default::default()
            },
        )),
    })
    .await
    .unwrap();
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(5), stream.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .msg,
        Some(server_to_agent::Msg::SessionReady(_))
    ));
    let assert_clean = || {
        let view = h.sessions.inspect(&h.host).unwrap();
        assert!(view.domains[0].memory_source.is_empty());
        assert!(view.domains[0].outside_processes.is_empty());
        assert!(view.domains[0].outside_processes_remainder.is_none());
    };
    assert_clean();
    let mut next = with_vllm(&h.host);
    diagnose(&mut next, 99 << 30);
    send.send(publish("optional-diagnostics", next.clone()))
        .await
        .unwrap();
    let answer = verdict(&mut stream).await;
    assert!(answer.accepted, "{}", answer.reason);
    assert_clean();
    diagnose(&mut next, 98 << 30);
    send.send(pb::AgentToServer {
        msg: Some(agent_to_server::Msg::ReportInventory(next)),
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if h.sessions.inspect(&h.host).unwrap().domains[0].observed_bytes == (98 << 30) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_clean();
    assert!(h.sessions.current_session(&h.host).is_some());
    h.server.abort();
}

// T07 T34: an accepted re-publication replaces the approved snapshot at once,
// the session view lists the new profile, and the session carries on.
#[tokio::test]
async fn an_accepted_republication_replaces_the_snapshot_live() {
    let h = enrolled().await;
    let (send, mut stream) = h.reconciled(BINARY_VERSION, all()).await;
    let next = with_vllm(&h.host);
    send.send(publish("01K00000000000000000000010", next.clone()))
        .await
        .unwrap();
    let answer = verdict(&mut stream).await;
    assert_eq!(answer.request_id, "01K00000000000000000000010");
    assert!(answer.accepted, "{}", answer.reason);
    let approved = h
        .state
        .lock()
        .unwrap()
        .store()
        .host_publication(&h.host)
        .unwrap()
        .unwrap();
    assert_eq!(approved.fingerprint, next.policy_fingerprint);
    let view = h.sessions.inspect(&h.host).unwrap();
    let names: Vec<&str> = view.profiles.iter().map(|p| p.name.as_str()).collect();
    assert!(names.contains(&"vllm"), "{names:?}");
    assert!(view.eligible);
    // The next refresh carries the new document and is accepted.
    send.send(pb::AgentToServer {
        msg: Some(agent_to_server::Msg::ReportInventory(next)),
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(h.sessions.current_session(&h.host).is_some());
    h.server.abort();
}

// T03 T07: a refused re-publication keeps the previous snapshot and the
// session, and says why.
#[tokio::test]
async fn a_refused_republication_keeps_the_snapshot_and_the_session() {
    let h = enrolled().await;
    let (send, mut stream) = h.reconciled(BINARY_VERSION, all()).await;
    let before = h
        .state
        .lock()
        .unwrap()
        .store()
        .host_publication(&h.host)
        .unwrap()
        .unwrap();
    let mut edited = with_vllm(&h.host);
    let mut document: Value = serde_json::from_str(&edited.approved_host_config_json).unwrap();
    // Within the 250ms..5s bound, so the document stays valid.
    document["load_report_interval"] = json!("2s");
    edited.approved_host_config_json = document.to_string();
    edited.policy_fingerprint = keystone_config::remote_resources::policy_fingerprint(&document);
    send.send(publish("r1", edited)).await.unwrap();
    let answer = verdict(&mut stream).await;
    assert!(!answer.accepted);
    assert!(
        answer.reason.contains("only runtime profiles"),
        "{}",
        answer.reason
    );
    let after = h
        .state
        .lock()
        .unwrap()
        .store()
        .host_publication(&h.host)
        .unwrap()
        .unwrap();
    assert_eq!(after.fingerprint, before.fingerprint);
    assert!(
        h.sessions.current_session(&h.host).is_some(),
        "the session stays"
    );
    h.server.abort();
}

// T34: a host that did not declare the capability may not send it.
#[tokio::test]
async fn an_undeclared_republication_ends_the_session() {
    let h = enrolled().await;
    let mut declared = all();
    declared.retain(|c| c != capabilities::LIVE_PROFILE_UPDATE);
    let (send, mut stream) = h.reconciled(BINARY_VERSION, declared).await;
    send.send(publish("r2", with_vllm(&h.host))).await.unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match stream.message().await {
                Err(status) => return status.code(),
                Ok(None) => return tonic::Code::Ok,
                Ok(Some(_)) => continue,
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(ended, tonic::Code::PermissionDenied);
    h.server.abort();
}

// T29 (SPEC §7.2, found live 2026-10-09): a host whose managed limit plus
// free reserve exceeds the memory it reports available is still accepted,
// and its publication returns the warning with the figures, by the domain's
// own name; with room for both, none.
#[tokio::test]
async fn a_publication_warns_when_limits_exceed_available_memory() {
    let h = enrolled().await;
    let mut short = inventory(&h.host);
    short.domains[0].available_bytes = 1 << 30;
    short.domains[0].observed_bytes = 1 << 30;
    let warnings = h.authority.publish_inventory(&h.host, &short).unwrap();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    for figure in [
        "unified memory has 1.0 GiB available",
        "managed limit plus its",
        "remaining reserve",
        "cannot be admitted until",
    ] {
        assert!(warnings[0].contains(figure), "{figure}: {warnings:?}");
    }
    h.server.abort();
    let h = enrolled().await;
    let roomy = inventory(&h.host);
    assert_eq!(
        h.authority.publish_inventory(&h.host, &roomy).unwrap(),
        Vec::<String>::new()
    );
    h.server.abort();
}

// T07 T33 (ADR 0018 §3, §4): the controller's validation of a live
// re-publication, called directly. An accepted one replaces the approved
// document; each refusal says why and keeps the previous document.
#[tokio::test]
async fn the_controller_republish_accepts_and_refuses_with_a_reason() {
    let h = enrolled().await;
    let startup = inventory(&h.host);
    h.authority.publish_inventory(&h.host, &startup).unwrap();
    let approved = |h: &Harness| {
        h.state
            .lock()
            .unwrap()
            .store()
            .host_publication(&h.host)
            .unwrap()
            .unwrap()
            .fingerprint
    };
    // A document that does not match its fingerprint.
    let mut forged = with_vllm(&h.host);
    forged.policy_fingerprint = startup.policy_fingerprint.clone();
    let reason = h
        .authority
        .republish_inventory(&h.host, &forged, &startup)
        .unwrap_err();
    assert!(reason.contains("fingerprint"), "{reason}");
    assert_eq!(approved(&h), startup.policy_fingerprint);
    // An added profile that the resolution rules refuse.
    let mut invalid = with_vllm(&h.host);
    let mut document: Value = serde_json::from_str(&invalid.approved_host_config_json).unwrap();
    document["runtime_profiles"]["vllm"]["executable"] = json!("vllm");
    invalid.approved_host_config_json = document.to_string();
    invalid.policy_fingerprint = keystone_config::remote_resources::policy_fingerprint(&document);
    let reason = h
        .authority
        .republish_inventory(&h.host, &invalid, &startup)
        .unwrap_err();
    assert!(reason.starts_with("profile vllm: "), "{reason}");
    assert_eq!(approved(&h), startup.policy_fingerprint);
    // Accepted: the approved document is the new one.
    let next = with_vllm(&h.host);
    h.authority
        .republish_inventory(&h.host, &next, &startup)
        .unwrap();
    assert_eq!(approved(&h), next.policy_fingerprint);
    // Based on a publication that is no longer the approved one: refused.
    let reason = h
        .authority
        .republish_inventory(&h.host, &next, &startup)
        .unwrap_err();
    assert!(reason.contains("changed since"), "{reason}");
    // Dropping a profile the server did not retire: refused, then accepted
    // once the retirement is confirmed.
    let reason = h
        .authority
        .republish_inventory(&h.host, &startup, &next)
        .unwrap_err();
    assert!(reason.contains("profile vllm"), "{reason}");
    assert_eq!(approved(&h), next.policy_fingerprint);
    assert!(matches!(
        h.state
            .lock()
            .unwrap()
            .store()
            .begin_profile_retirement(&h.host, "vllm", "k", 1, 10, false)
            .unwrap(),
        keystone_store::profile_retirement::RetirementStart::Clear
    ));
    h.authority
        .republish_inventory(&h.host, &startup, &next)
        .unwrap();
    assert_eq!(approved(&h), startup.policy_fingerprint);
    h.server.abort();
}

use keystone_controller::profile_retirement::{ProfileRetirements, RetirementStep};

/// A scripted retirement service: `begin` answers `first`; `poll` answers
/// `None` `waits` times, then `last`.
struct Scripted {
    first: RetirementStep,
    waits: std::sync::atomic::AtomicUsize,
    last: RetirementStep,
    seen: Mutex<Vec<(String, String, String, bool)>>,
}

impl ProfileRetirements for Scripted {
    fn begin(&self, host: &str, profile: &str, key: &str, drain: bool) -> RetirementStep {
        self.seen
            .lock()
            .unwrap()
            .push((host.into(), profile.into(), key.into(), drain));
        self.first.clone()
    }
    fn poll(&self, _: &str, _: &str, _: &str) -> Option<RetirementStep> {
        if self.waits.load(std::sync::atomic::Ordering::SeqCst) > 0 {
            self.waits.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            None
        } else {
            Some(self.last.clone())
        }
    }
}

fn retire(request_id: &str, profile: &str, drain: bool) -> pb::AgentToServer {
    pb::AgentToServer {
        msg: Some(agent_to_server::Msg::RetireProfile(pb::RetireProfile {
            request_id: request_id.into(),
            profile: profile.into(),
            drain,
        })),
    }
}

async fn retirement(stream: &mut tonic::Streaming<pb::ServerToAgent>) -> pb::ProfileRetirement {
    loop {
        match tokio::time::timeout(Duration::from_secs(10), stream.message())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .msg
        {
            Some(server_to_agent::Msg::ProfileRetirement(r)) => return r,
            Some(server_to_agent::Msg::Heartbeat(_)) => continue,
            other => panic!("expected ProfileRetirement, got {other:?}"),
        }
    }
}

// T16 T32: in use without drain is refused with the list; with drain the
// host hears `draining`, then `confirmed` only when the service confirms.
#[tokio::test]
async fn a_retirement_answers_in_use_or_drains_then_confirms() {
    let h = enrolled().await;
    let service = Arc::new(Scripted {
        first: RetirementStep::InUse(vec!["q14".into()]),
        waits: 0.into(),
        last: RetirementStep::Confirmed,
        seen: Mutex::new(vec![]),
    });
    h.sessions.with_profile_retirements(service.clone());
    let (send, mut stream) = h.reconciled(BINARY_VERSION, all()).await;
    send.send(retire("req-1", "local", false)).await.unwrap();
    let answer = retirement(&mut stream).await;
    assert_eq!(
        (answer.request_id.as_str(), answer.outcome.as_str()),
        ("req-1", "in_use")
    );
    assert_eq!(answer.deployments, vec!["q14".to_string()]);
    assert_eq!(
        service.seen.lock().unwrap()[0],
        (
            h.host.clone(),
            "local".into(),
            format!("{}:req-1", h.host),
            false
        )
    );

    let draining = Arc::new(Scripted {
        first: RetirementStep::Draining(vec!["q14".into()]),
        waits: 2.into(),
        last: RetirementStep::Confirmed,
        seen: Mutex::new(vec![]),
    });
    h.sessions.with_profile_retirements(draining);
    send.send(retire("req-2", "local", true)).await.unwrap();
    assert_eq!(retirement(&mut stream).await.outcome, "draining");
    let last = retirement(&mut stream).await;
    assert_eq!(
        (last.request_id.as_str(), last.outcome.as_str()),
        ("req-2", "confirmed")
    );
    h.server.abort();
}

// T32: an unsettled drain answers `holding`, naming what is unsettled.
#[tokio::test]
async fn an_unsettled_drain_answers_holding() {
    let h = enrolled().await;
    h.sessions.with_profile_retirements(Arc::new(Scripted {
        first: RetirementStep::Draining(vec!["q14".into()]),
        waits: 0.into(),
        last: RetirementStep::Holding(vec!["q14".into()]),
        seen: Mutex::new(vec![]),
    }));
    let (send, mut stream) = h.reconciled(BINARY_VERSION, all()).await;
    send.send(retire("req-3", "local", true)).await.unwrap();
    assert_eq!(retirement(&mut stream).await.outcome, "draining");
    let last = retirement(&mut stream).await;
    assert_eq!(last.outcome, "holding");
    assert_eq!(last.deployments, vec!["q14".to_string()]);
    h.server.abort();
}

// T37: an invalid profile name, or a server with no retirement service, is
// refused without ending the session.
#[tokio::test]
async fn a_malformed_or_unserved_retirement_is_refused() {
    let h = enrolled().await;
    let (send, mut stream) = h.reconciled(BINARY_VERSION, all()).await;
    send.send(retire("req-4", "local", false)).await.unwrap();
    let answer = retirement(&mut stream).await;
    assert_eq!(answer.outcome, "refused");
    assert!(!answer.reason.is_empty());
    send.send(retire("req-5", "Not A Name", false))
        .await
        .unwrap();
    assert_eq!(retirement(&mut stream).await.outcome, "refused");
    assert!(h.sessions.current_session(&h.host).is_some());
    h.server.abort();
}

// T37: with a retirement service installed, an invalid profile name is
// refused before the service is asked, and the session stays up.
#[tokio::test]
async fn an_invalid_profile_name_is_refused_with_a_service_installed() {
    let h = enrolled().await;
    let service = Arc::new(Scripted {
        first: RetirementStep::Confirmed,
        waits: 0.into(),
        last: RetirementStep::Confirmed,
        seen: Mutex::new(vec![]),
    });
    h.sessions.with_profile_retirements(service.clone());
    let (send, mut stream) = h.reconciled(BINARY_VERSION, all()).await;
    send.send(retire("req-6", "Not A Name", true))
        .await
        .unwrap();
    let answer = retirement(&mut stream).await;
    assert_eq!(
        (answer.request_id.as_str(), answer.outcome.as_str()),
        ("req-6", "refused")
    );
    assert!(!answer.reason.is_empty());
    assert!(service.seen.lock().unwrap().is_empty());
    assert!(h.sessions.current_session(&h.host).is_some());
    h.server.abort();
}

use keystone_agent::control_socket::{ControlHandler, ControlRequest};
use keystone_agent::host_control::HostControl;
use keystone_agent::profiles::{HostProfiles, ProfileSet};
use keystone_agent::session::{run_session_with_updates, ProfileUpdates};
use keystone_config::registration::EnginesFile;

/// A running agent session with live updates, its host document on disk, and
/// the control handler over both.
struct Agent {
    updates: Arc<ProfileUpdates>,
    control: Arc<HostControl>,
    document: std::path::PathBuf,
    stop: tokio::sync::watch::Sender<bool>,
    session: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl Agent {
    /// Stop the session and wait for it, so nothing outlives the test.
    async fn stop(self) {
        self.stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), self.session)
            .await
            .unwrap()
            .unwrap();
    }
}

async fn agent(h: &Harness) -> Agent {
    let dir = directory();
    // The role's configuration directory, apart from its state (as
    // `/etc/keystone` is under the system units), so a test can make it
    // read-only to the role.
    let etc = dir.path().join("etc");
    std::fs::create_dir(&etc).unwrap();
    let document = etc.join("host.yaml");
    let host = prepared_document_at(dir.path());
    std::fs::write(&document, host.to_string()).unwrap();
    let config = keystone_config::remote_roles::HostConfig::parse(&host.to_string()).unwrap();
    let inv = inventory_document(&h.host, &host);
    let profiles = HostProfiles::new(ProfileSet::new(config.clone(), inv.clone()));
    let updates = ProfileUpdates::new(profiles);
    let journal = keystone_agent::journal::HostJournal::open(
        dir.path(),
        &h.identity.controller_id(),
        &h.host,
    )
    .unwrap();
    let control = HostControl::new(
        document.clone(),
        keystone_config::test_support::host_engines_path(&document),
        config,
        updates.clone(),
        journal.clone(),
    );
    let (stop, shutdown) = tokio::sync::watch::channel(false);
    // PendingEnrollment is not Clone: the session owns a copy loaded from
    // the harness's identity directory.
    let identity =
        PendingEnrollment::load(&IdentityDirectory::open(h.dirs.1.path()).unwrap()).unwrap();
    let u = updates.clone();
    let session = tokio::spawn(async move {
        let _ =
            run_session_with_updates(&identity, journal, inv, shutdown, None, None, Some(u)).await;
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while !updates.connected() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    Agent {
        updates,
        control,
        document,
        stop,
        session,
        _dir: dir,
    }
}

/// `engine add`'s write: `vllm` into the engines file beside `document`.
fn add_vllm_to(document: &std::path::Path) {
    use keystone_config::registration::{lock_engines, write_engines};
    let path = keystone_config::test_support::host_engines_path(document);
    let lock = lock_engines(&path).unwrap();
    let mut engines = EnginesFile::load(&path).unwrap();
    let with: Value = serde_json::from_str(&with_vllm("x").approved_host_config_json).unwrap();
    engines
        .profiles
        .insert("vllm".into(), with["runtime_profiles"]["vllm"].clone());
    write_engines(&engines, &lock, Some(&prepared_document())).unwrap();
}

fn approved_fingerprint(h: &Harness) -> String {
    h.state
        .lock()
        .unwrap()
        .store()
        .host_publication(&h.host)
        .unwrap()
        .unwrap()
        .fingerprint
}

// T07 T34: an added profile is published live and promoted on acceptance.
#[tokio::test]
async fn an_added_profile_is_published_and_promoted() {
    let h = enrolled().await;
    let a = agent(&h).await;
    add_vllm_to(&a.document);
    let host_before = std::fs::read(&a.document).unwrap();
    let reply = a.control.handle(ControlRequest::Add).await;
    assert_eq!(reply["published"], "published", "{reply}");
    assert!(a
        .updates
        .profiles()
        .accepted()
        .config
        .profiles
        .contains_key("vllm"));
    assert_eq!(
        std::fs::read(&a.document).unwrap(),
        host_before,
        "host.yaml is never rewritten"
    );
    let approved = h
        .state
        .lock()
        .unwrap()
        .store()
        .host_publication(&h.host)
        .unwrap()
        .unwrap();
    assert!(approved.config_json.contains("\"vllm\""));
    // Nothing changed since: not published again.
    assert_eq!(
        a.control.handle(ControlRequest::Add).await["published"],
        "unchanged"
    );
    // `list` reports the session, the capability and the accepted profile.
    let list = a.control.handle(ControlRequest::List).await;
    assert_eq!(list["ok"], true, "{list}");
    assert_eq!(list["connected"], true);
    assert_eq!(list["live_profile_update"], true);
    assert_eq!(list["accepted"]["vllm"]["engine"], "vllm", "{list}");
    a.stop().await;
    h.server.abort();
}

// T03 (Review Focus 1): an edit outside runtime_profiles is not published live.
#[tokio::test]
async fn a_reload_refuses_a_document_changed_outside_profiles() {
    let h = enrolled().await;
    let a = agent(&h).await;
    let mut doc: Value = prepared_document();
    // Within the 250ms..5s bound, so the document itself stays valid.
    doc["load_report_interval"] = json!("2s");
    std::fs::write(&a.document, doc.to_string()).unwrap();
    let before = approved_fingerprint(&h);
    let reply = a.control.handle(ControlRequest::Add).await;
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["code"], "publish_rejected");
    assert!(
        reply["message"]
            .as_str()
            .unwrap()
            .contains("restart the role"),
        "{reply}"
    );
    assert!(!a.updates.profiles().publishing());
    assert_eq!(approved_fingerprint(&h), before);
    a.stop().await;
    h.server.abort();
}

// T16 (review decision C1): the role retires a published profile and
// answers once the server confirms, writing nothing: its configuration
// directory may be read-only to it (ProtectSystem=strict under the system
// units). The CLI then rewrites engines.yaml, and the reload it asks for
// publishes the removal; host.yaml is never rewritten.
#[tokio::test]
async fn a_confirmed_retirement_writes_nothing_and_the_reload_publishes_the_removal() {
    let h = enrolled().await;
    h.sessions.with_profile_retirements(Arc::new(Scripted {
        first: RetirementStep::Confirmed,
        waits: 0.into(),
        last: RetirementStep::Confirmed,
        seen: Mutex::new(vec![]),
    }));
    let a = agent(&h).await;
    add_vllm_to(&a.document);
    assert_eq!(
        a.control.handle(ControlRequest::Add).await["published"],
        "published"
    );
    let engines_path = keystone_config::test_support::host_engines_path(&a.document);
    let host_before = std::fs::read(&a.document).unwrap();
    let engines_before = std::fs::read(&engines_path).unwrap();
    // The scripted service confirms without the store row the publication
    // transaction needs; write it as StoreRetirements would.
    h.state
        .lock()
        .unwrap()
        .store()
        .begin_profile_retirement(&h.host, "vllm", "k", 1, i64::MAX / 2, false)
        .unwrap();
    let etc = a.document.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o555)).unwrap();
    let reply = a
        .control
        .handle(ControlRequest::Remove {
            profile: "vllm".into(),
            drain: false,
        })
        .await;
    std::fs::set_permissions(&etc, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(reply, json!({"ok": true, "retired": true}));
    assert_eq!(std::fs::read(&engines_path).unwrap(), engines_before);
    // The CLI's write, then its reload.
    {
        use keystone_config::registration::{lock_engines, write_engines};
        let lock = lock_engines(&engines_path).unwrap();
        let mut engines = EnginesFile::load(&engines_path).unwrap();
        engines.profiles.remove("vllm");
        write_engines(&engines, &lock, None).unwrap();
    }
    let reply = a.control.handle(ControlRequest::Add).await;
    assert_eq!(reply["published"], "published", "{reply}");
    assert_eq!(std::fs::read(&a.document).unwrap(), host_before);
    assert!(!a
        .updates
        .profiles()
        .accepted()
        .config
        .profiles
        .contains_key("vllm"));
    assert!(h
        .state
        .lock()
        .unwrap()
        .store()
        .profile_retirement(&h.host, "vllm")
        .unwrap()
        .is_none());
    // A profile the host does not publish: nothing to retire.
    let reply = a
        .control
        .handle(ControlRequest::Remove {
            profile: "vllm".into(),
            drain: false,
        })
        .await;
    assert_eq!(reply, json!({"ok": true, "retired": false}));
    a.stop().await;
    h.server.abort();
}

// T16 T32: removal while in use writes nothing.
#[tokio::test]
async fn a_removal_in_use_writes_nothing() {
    let h = enrolled().await;
    h.sessions.with_profile_retirements(Arc::new(Scripted {
        first: RetirementStep::InUse(vec!["q14".into()]),
        waits: 0.into(),
        last: RetirementStep::Confirmed,
        seen: Mutex::new(vec![]),
    }));
    let a = agent(&h).await;
    add_vllm_to(&a.document);
    assert_eq!(
        a.control.handle(ControlRequest::Add).await["published"],
        "published"
    );
    let engines = keystone_config::test_support::host_engines_path(&a.document);
    let before = std::fs::read(&engines).unwrap();
    let reply = a
        .control
        .handle(ControlRequest::Remove {
            profile: "vllm".into(),
            drain: false,
        })
        .await;
    assert_eq!(reply["code"], "profile_in_use", "{reply}");
    assert_eq!(reply["deployments"], json!(["q14"]));
    assert_eq!(std::fs::read(&engines).unwrap(), before);
    assert!(a
        .updates
        .profiles()
        .accepted()
        .config
        .profiles
        .contains_key("vllm"));
    // A profile declared in host.yaml is the operator's: never removed here.
    let theirs = a
        .control
        .handle(ControlRequest::Remove {
            profile: "local".into(),
            drain: false,
        })
        .await;
    assert_eq!(theirs["code"], "invalid_config", "{theirs}");
    a.stop().await;
    h.server.abort();
}

// Owner decision 2026-09-25: without a session, a published profile is not removed.
#[tokio::test]
async fn a_removal_without_a_session_writes_nothing() {
    let dir = directory();
    let document = dir.path().join("host.yaml");
    std::fs::write(&document, prepared_document_at(dir.path()).to_string()).unwrap();
    let journal = keystone_agent::journal::HostJournal::open(dir.path(), "c", "h").unwrap();
    add_vllm_to(&document);
    let config = keystone_config::remote_roles::HostConfig::load(&document).unwrap();
    let set = ProfileSet::new(config.clone(), with_vllm("h"));
    let updates = ProfileUpdates::new(HostProfiles::new(set));
    let control = HostControl::new(
        document.clone(),
        keystone_config::test_support::host_engines_path(&document),
        config,
        updates,
        journal,
    );
    let reply = control
        .handle(ControlRequest::Remove {
            profile: "vllm".into(),
            drain: true,
        })
        .await;
    assert_eq!(reply["code"], "agent_unreachable", "{reply}");
    assert!(
        EnginesFile::load(&keystone_config::test_support::host_engines_path(&document))
            .unwrap()
            .profiles
            .contains_key("vllm")
    );
}

// T34 (ADR 0017, 0018 §3): a server that does not advertise
// live_profile_update gets no PublishProfiles or RetireProfile. `add` says a
// restart publishes the change; a published profile is not removed.
#[tokio::test]
async fn a_peer_without_live_updates_gets_the_restart_fallback() {
    let dir = directory();
    let document = dir.path().join("host.yaml");
    std::fs::write(&document, prepared_document_at(dir.path()).to_string()).unwrap();
    let journal = keystone_agent::journal::HostJournal::open(dir.path(), "c", "h").unwrap();
    let config = keystone_config::remote_roles::HostConfig::load(&document).unwrap();
    let updates = ProfileUpdates::new(HostProfiles::new(ProfileSet::new(
        config.clone(),
        inventory("h"),
    )));
    // Connected to a server whose SessionReady listed no capabilities.
    updates.observe_session(Some(&[]));
    let control = HostControl::new(
        document.clone(),
        keystone_config::test_support::host_engines_path(&document),
        config,
        updates.clone(),
        journal,
    );
    add_vllm_to(&document);
    let reply = control.handle(ControlRequest::Add).await;
    assert_eq!(reply["published"], "restart_required", "{reply}");
    assert!(!updates.profiles().publishing());
    assert!(!updates
        .profiles()
        .accepted()
        .config
        .profiles
        .contains_key("vllm"));
    // Pretend the profile was published at start (as after a restart).
    let loaded = keystone_config::remote_roles::HostConfig::load(&document).unwrap();
    updates
        .profiles()
        .replace(ProfileSet::new(loaded, with_vllm("h")));
    let engines = keystone_config::test_support::host_engines_path(&document);
    let before = std::fs::read(&engines).unwrap();
    let reply = control
        .handle(ControlRequest::Remove {
            profile: "vllm".into(),
            drain: false,
        })
        .await;
    assert_eq!(reply["code"], "publish_rejected", "{reply}");
    assert!(
        reply["message"].as_str().unwrap().contains("restart"),
        "{reply}"
    );
    assert_eq!(std::fs::read(&engines).unwrap(), before);
}

// T07 T34 (ADR 0018 §3): without a session an added profile becomes the
// accepted set, which the next session publishes; a document that drops a
// published profile is never accepted that way (owner decision 2026-09-25).
#[tokio::test]
async fn an_add_without_a_session_waits_for_the_next_one() {
    let dir = directory();
    let document = dir.path().join("host.yaml");
    std::fs::write(&document, prepared_document_at(dir.path()).to_string()).unwrap();
    let journal = keystone_agent::journal::HostJournal::open(dir.path(), "c", "h").unwrap();
    let config = keystone_config::remote_roles::HostConfig::load(&document).unwrap();
    let updates = ProfileUpdates::new(HostProfiles::new(ProfileSet::new(
        config.clone(),
        inventory("h"),
    )));
    let control = HostControl::new(
        document.clone(),
        keystone_config::test_support::host_engines_path(&document),
        config,
        updates.clone(),
        journal,
    );
    add_vllm_to(&document);
    let reply = control.handle(ControlRequest::Add).await;
    assert_eq!(reply["published"], "pending_session", "{reply}");
    let accepted = updates.profiles().accepted();
    assert!(accepted.config.profiles.contains_key("vllm"));
    assert!(!updates.profiles().publishing());
    // The engines file loses `vllm` behind the role's back: not accepted.
    let engines = keystone_config::test_support::host_engines_path(&document);
    std::fs::remove_file(&engines).unwrap();
    let reply = control.handle(ControlRequest::Add).await;
    assert_eq!(reply["code"], "agent_unreachable", "{reply}");
    assert!(updates
        .profiles()
        .accepted()
        .config
        .profiles
        .contains_key("vllm"));
}
