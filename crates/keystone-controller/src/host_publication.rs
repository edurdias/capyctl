//! SPEC §§4.2,7,13: peer-bound preparation, independently from model readiness.
use crate::ownership::SharedCoordinatorState;
use keystone_protocol::pb::ReportInventory;
#[derive(Debug, Default, thiserror::Error)]
#[error("host preparation publication refused{}", .reason.as_deref().map(|r| format!(": {r}")).unwrap_or_default())]
pub struct PublicationError {
    /// An operator-safe reason, when the refusal has one the host can act on
    /// (ADR 0019: a hand-written policy whose shape changed).
    pub reason: Option<String>,
}

/// SPEC §4.2: profile eligibility, derived only from evidence the controller
/// accepted, never from a claim. A host is eligible for placement when its
/// inventory carries an approved preparation (the one `publish` accepted) and at
/// least one reported runtime profile resolves in that approved document with
/// the same build fingerprint. A profile the host reports `disabled` or
/// `unsupported` is negative evidence and never counts. ADR 0011: a reported
/// `qualified` grants nothing more than `unknown`; qualification is not an
/// input. Connectivity (a live, reconciled session) is the caller's half, and
/// so is a pending drain (owner decision 4, `Store::host_drain_pending`), which
/// `AgentSessions::eligible_hosts` and the session view apply on top of this.
pub fn eligible(inventory: &ReportInventory) -> bool {
    if inventory.approved_host_config_json.is_empty() {
        return false;
    }
    let Ok(config) =
        keystone_config::remote_roles::HostConfig::parse(&inventory.approved_host_config_json)
    else {
        return false;
    };
    inventory.profiles.iter().any(|profile| {
        !matches!(profile.eligibility.as_str(), "disabled" | "unsupported")
            && config.profiles.get(&profile.name).is_some_and(|approved| {
                // SPEC R01/T68; ADR 0038: an older host's raw inventory is
                // not evidence that its release-held-out engine can run.
                approved["engine"]
                    .as_str()
                    .and_then(keystone_config::engine_policy::Engine::from_name)
                    .is_some()
                    // The same derivation the host uses when it reports the profile.
                    && approved["build_fingerprint"].as_str().unwrap_or("unknown")
                        == profile.build_fingerprint
            })
    })
}
/// ADR 0019: whether the approved policy `inventory` carries declares a
/// device memory domain. A document without a resolvable policy declares none.
pub fn declares_device_domains(inventory: &ReportInventory) -> bool {
    keystone_config::remote_roles::HostConfig::parse(&inventory.approved_host_config_json)
        .ok()
        .filter(|config| config.document.get("resource_policy").is_some())
        .and_then(|config| {
            keystone_config::remote_resources::local_host_document(&config.document).ok()
        })
        .and_then(|local| keystone_config::effective::normalize_host_policy(&local).ok())
        .is_some_and(|policy| {
            policy
                .domains
                .values()
                .any(|d| d.memory == keystone_config::effective::DomainMemory::Device)
        })
}
/// Publishes the host's approved preparation and resource policy. Returns the
/// memory headroom warnings for the host's domains (SPEC §7.2, see
/// `Store::memory_headroom_warnings`), already written to the role log.
pub fn publish(
    state: &SharedCoordinatorState,
    host_id: &str,
    inventory: &ReportInventory,
) -> Result<Vec<String>, PublicationError> {
    if inventory.approved_host_config_json.is_empty() {
        // An unprepared connected host grants no executable/profile authority.
        return if inventory.profiles.is_empty() {
            Ok(Vec::new())
        } else {
            Err(PublicationError::default())
        };
    }
    let config =
        keystone_config::remote_roles::HostConfig::parse(&inventory.approved_host_config_json)
            .map_err(|_| PublicationError::default())?;
    if keystone_config::remote_resources::policy_fingerprint(&config.document)
        != inventory.policy_fingerprint
    {
        return Err(PublicationError::default());
    }
    let now = keystone_protocol::now_unix_ms();
    let publication = keystone_store::host_publication::HostPublication {
        host_id: host_id.into(),
        config_json: config.document.to_string(),
        boot_id: inventory.host_boot_id.clone(),
        fingerprint: inventory.policy_fingerprint.clone(),
        received_at_ms: now,
    };
    let state = state.lock().map_err(|_| PublicationError::default())?;
    let mut local = keystone_config::remote_resources::local_host_document(&config.document)
        .map_err(|_| PublicationError::default())?;
    // SPEC R01/T68, ADR 0038 amendment: a profile for an engine this release
    // does not know is skipped when the publication is stored, so it is not
    // held to this release's typed profile shape here either, with or without
    // a `resource_policy`.
    keystone_config::registration::filter_runtime_profiles(&mut local);
    keystone_config::effective::validate_host_runtime_profiles(&local).map_err(|error| {
        PublicationError {
            // SPEC §4.2 / T03: name the invalid typed field, never its value.
            reason: Some(format!("{} at {}", error.code, error.path)),
        }
    })?;
    let mut warnings = Vec::new();
    if config.document.get("resource_policy").is_some() {
        let policy =
            keystone_config::effective::normalize_host_policy(&local).map_err(|error| {
                PublicationError {
                    // SPEC §4.2 / T03: name the invalid typed field, never its value.
                    reason: Some(format!("{} at {}", error.code, error.path)),
                }
            })?;
        let mut observations = Vec::new();
        for (domain, declared) in &policy.domains {
            let mut matches = inventory.domains.iter().filter(|d| &d.domain_id == domain);
            let observation = matches.next().ok_or_else(PublicationError::default)?;
            // ADR 0019: a `device` observation is the GPU of a device domain
            // the approved policy declares, and names that domain's device.
            let device_kind = observation.kind == "device";
            if device_kind
                && (declared.memory != keystone_config::effective::DomainMemory::Device
                    || declared.device.as_deref() != Some(observation.device_id.as_str()))
            {
                return Err(PublicationError::default());
            }
            if matches.next().is_some()
                || observation.capacity_bytes <= 0
                || observation.available_bytes < 0
                || observation.available_bytes > observation.capacity_bytes
                || observation.observed_at_unix_ms < 0
                || observation.observed_at_unix_ms > now + 500
                || now - observation.observed_at_unix_ms > policy.observation_ttl_ms
            {
                return Err(PublicationError::default());
            }
            observations.push(keystone_domain::resources::MemoryObservation {
                domain: domain.clone(),
                capacity_bytes: observation.capacity_bytes,
                available_bytes: observation.available_bytes,
                // SPEC §7: freshness is judged on the controller clock. A host
                // clock that leads within the bound above is not a future sample;
                // it is received now, and the ledger never sees a future time.
                sampled_at_ms: observation.observed_at_unix_ms.min(now),
                outside_processes: crate::agent_sessions::outside_processes_of(observation),
            });
        }
        state
            .store()
            .import_remote_resource_policy(state.session(), host_id, &policy, &observations, now)
            .map_err(|error| match error {
                // ADR 0019: the host is told what differs and what to do.
                shape @ keystone_store::resource_policy::ResourcePolicyError::ShapeChanged {
                    ..
                } => PublicationError {
                    reason: Some(shape.to_string()),
                },
                _ => PublicationError::default(),
            })?;
        // SPEC §7.2 (found live 2026-10-09): limits that fit the total may
        // still not fit the memory available now. Evidence for the operator
        // only: a warning that cannot be computed never refuses the host.
        let scoped: Vec<_> = observations
            .iter()
            .map(|o| keystone_domain::resources::MemoryObservation {
                domain: keystone_config::remote_resources::ledger_key(host_id, "domain", &o.domain),
                ..o.clone()
            })
            .collect();
        warnings = state
            .store()
            .memory_headroom_warnings(host_id, &scoped)
            .unwrap_or_default();
    }
    // Publish executable authority only after all resource observations validate.
    // A rejected policy import must not replace the previously approved snapshot.
    // SPEC §§3.1, 7.3: a host that keeps one journal claim per launch says
    // so; anything else (an older agent) keeps single-claim placement.
    // ADR 0013 §4 (P1): "per_instance" is a per-launch journal that also
    // fences per instance, so two instances of one deployment may share it.
    let claims = match inventory.launch_claims.as_str() {
        "per_launch" => Some(keystone_store::host_publication::LaunchClaims::PerLaunch),
        "per_instance" => Some(keystone_store::host_publication::LaunchClaims::PerInstance),
        _ => None,
    };
    state
        .store()
        .publish_host_configuration_with_launch_claims(&publication, claims)
        .map_err(|_| {
            let mut runnable = config.document.clone();
            keystone_config::registration::filter_runtime_profiles(&mut runnable);
            PublicationError {
                // ADR 0044 §5: keep the control channel available to reconcile a
                // lost uninstall reply, without publishing executable authority.
                reason: state
                    .store()
                    .engine_install_document_fenced(host_id, &runnable)
                    .ok()
                    .filter(|fenced| *fenced)
                    .map(|_| "installation_fenced".to_owned()),
            }
        })?;
    // ADR 0033 §§9, 10 (lifecycle design §9): a host that publishes
    // `lmcache: off` or `retention: zero` has every instance there whose
    // launch runs a server stopped with it, as a standalone role start does;
    // a Ready one is owed a start without LMCache (the coordinator's relaunch
    // pass). Its stops are accepted here and driven by the coordinator; one
    // refused now is asked again at the host's next publication.
    if let Some(reason) = lmcache_retirement(&config.document) {
        match state
            .store()
            .retire_lmcache_on_host(state.session(), host_id, reason, now)
        {
            Ok(stops) if !stops.is_empty() => keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Warning,
                &format!(
                    "Host {host_id}: its settings say `{}`; {} instance{} with an LMCache server \
                     stop{} with it",
                    match reason {
                        keystone_config::lmcache::LmcacheOffReason::HostOff => "lmcache: off",
                        _ => "retention: zero",
                    },
                    stops.len(),
                    if stops.len() == 1 { "" } else { "s" },
                    if stops.len() == 1 { "s" } else { "" },
                ),
            ),
            Ok(_) => {}
            // Evidence for the operator only: the publication stands, and the
            // host's servers are refused re-proof under these settings.
            Err(error) => keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Warning,
                &format!("Host {host_id}: its LMCache servers could not be stopped yet: {error}"),
            ),
        }
    }
    for warning in &warnings {
        keystone_domain::role_log::notice(
            keystone_domain::role_log::Level::Warning,
            &format!("Host {host_id}: {warning}"),
        );
    }
    Ok(warnings)
}

/// ADR 0033 §§9, 10: why a host's published settings retire its LMCache
/// servers, `host_off` before `retention_zero` as a standalone role names
/// it; `None` when they allow LMCache.
pub fn lmcache_retirement(
    document: &serde_json::Value,
) -> Option<keystone_config::lmcache::LmcacheOffReason> {
    use keystone_config::lmcache::{HostLmcache, LmcacheOffReason, Retention};
    match keystone_config::lmcache::host_settings(document) {
        (HostLmcache::Off, _) => Some(LmcacheOffReason::HostOff),
        (_, Retention::Zero) => Some(LmcacheOffReason::RetentionZero),
        _ => None,
    }
}

/// ADR 0018 §3: a live re-publication, validated like a startup publication
/// (`HostConfig::parse`, fingerprint), with every added profile checked by
/// the rules resolution applies, then stored only if runtime profiles alone
/// changed and every dropped profile's retirement was confirmed. `Err` is
/// the operator-safe reason; the previous approved document stays.
pub fn republish(
    state: &SharedCoordinatorState,
    host_id: &str,
    inventory: &ReportInventory,
    previous: &ReportInventory,
) -> Result<(), String> {
    let mut config =
        keystone_config::remote_roles::HostConfig::parse(&inventory.approved_host_config_json)
            .map_err(|e| format!("the document is not a valid host document: {}", e.detail))?;
    if keystone_config::remote_resources::policy_fingerprint(&config.document)
        != inventory.policy_fingerprint
    {
        return Err("the document does not match its fingerprint".into());
    }
    let mut old =
        keystone_config::remote_roles::HostConfig::parse(&previous.approved_host_config_json)
            .map_err(|_| "the approved document could not be read".to_owned())?;
    // SPEC R01/T68; ADR 0038: validate added runnable profiles only, after
    // authenticating the original source. Keep that source for diagnostics.
    let publication = keystone_store::host_publication::HostPublication {
        host_id: host_id.into(),
        config_json: config.document.to_string(),
        boot_id: inventory.host_boot_id.clone(),
        fingerprint: inventory.policy_fingerprint.clone(),
        received_at_ms: keystone_protocol::now_unix_ms(),
    };
    keystone_config::registration::filter_runtime_profiles(&mut old.document);
    keystone_config::registration::filter_runtime_profiles(&mut config.document);
    for added in keystone_config::registration::added_profiles(&old.document, &config.document) {
        keystone_config::registration::check_profile(
            &added,
            &config.document["runtime_profiles"][&added],
        )
        .map_err(|e| format!("profile {added}: {}", e.detail))?;
    }
    let state = state
        .lock()
        .map_err(|_| "the server could not record the publication".to_owned())?;
    state
        .store()
        .republish_host_configuration(&publication, &previous.policy_fingerprint)
        .map_err(|refusal| refusal.reason())
}

#[cfg(test)]
mod tests {
    use super::*;
    use keystone_domain::completion::{
        CompletionEvidence, Milestone, OwnedLaunchReceipt, ProcessIdentity,
    };
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    /// The enrolled hosts' names, which placement names them by.
    const NAMES: [&str; 2] = ["spark-a", "spark-b"];

    /// Two enrolled hosts that declared `lmcache`, each publishing the vLLM
    /// golden host on vLLM 0.32.0 with LMCache 0.5.6 registered, and one
    /// `restart_only` deployment with an instance Ready on each, its launch
    /// running an LMCache server. CPU only: every launch is scripted evidence.
    struct Hosts {
        _dir: tempfile::TempDir,
        state: SharedCoordinatorState,
        sql: rusqlite::Connection,
        hosts: [String; 2],
        deployment: String,
    }

    fn document(settings: Value) -> Value {
        let golden: Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = golden["input"]["host"].clone();
        let profile = &mut host["runtime_profiles"]["local"];
        profile["build_fingerprint"] = json!("0.32.0");
        profile["lmcache"] =
            json!({"version": "0.5.6", "digest": format!("sha256:{}", "0".repeat(64))});
        host["resource_policy"]["domains"]["unified"]["host_kv_limit"] = json!("8GiB");
        host["state_dir"] = json!("/home/operator/.local/state/keystone");
        host["identity_dir"] = json!("/home/operator/.local/state/keystone/identity");
        host["ingress"] = json!({
            "transport": "trusted_private_link",
            "address": "http://100.64.0.2:9443",
            "bind": "100.64.0.2:9443"
        });
        for (key, value) in settings.as_object().unwrap() {
            host[key] = value.clone();
        }
        host
    }

    // Frozen vLLM output shared by v0.1.12 and 5879015f, not generated by
    // today's builder. registration.rs:659-692 / :904-945 always emit all
    // four typed fields below. Their tests/registration.rs:630-648 /
    // :743-761 freeze this exact default profile.
    fn historical_registered_profile() -> Value {
        json!({
            "engine": "vllm",
            "revision": 1,
            "executable": "/home/u/venv/bin/vllm",
            "build_fingerprint": "0.29.0",
            "args": [],
            "env": {},
            "log_policy": {"max_file_bytes": "16MiB", "retained_files": 3},
            "security": {
                "deep_park": "enabled",
                "trust_remote_code": false,
                "credential_ref": "secret://engine-key",
                "admin_credential_ref": "secret://admin-key"
            }
        })
    }

    fn historical_profile_inventory(source: &Value) -> ReportInventory {
        let now = keystone_protocol::now_unix_ms();
        ReportInventory {
            approved_host_config_json: source.to_string(),
            policy_fingerprint: keystone_config::remote_resources::policy_fingerprint(source),
            host_boot_id: "boot".into(),
            profiles: source["runtime_profiles"]
                .as_object()
                .unwrap()
                .iter()
                .map(
                    |(name, profile)| keystone_protocol::pb::RuntimeProfileStatus {
                        name: name.clone(),
                        build_fingerprint: profile["build_fingerprint"].as_str().unwrap().into(),
                        eligibility: "unknown".into(),
                        ..Default::default()
                    },
                )
                .collect(),
            domains: vec![keystone_protocol::pb::DomainObservation {
                domain_id: "unified".into(),
                kind: "system".into(),
                observed_bytes: 100 << 30,
                observed_at_unix: now / 1000,
                capacity_bytes: 128 << 30,
                available_bytes: 100 << 30,
                observed_at_unix_ms: now,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    // T03 T34 T68: SPEC §§4.2, 8.1, 12 / ADR 0017. Supported historical
    // profiles still publish, with or without a resource policy; the release
    // holdout must not reject unrelated engines. Both revisions merge profiles
    // unchanged (registration.rs:252-283 / :254-285), then publish the complete
    // document (cli/src/remote_roles.rs:1083-1103 / :1126-1149 and
    // agent/src/profiles.rs:63-69 at both revisions).
    #[test]
    fn historical_runtime_profile_shapes_publish_with_and_without_resource_policy() {
        let lab = Hosts::new();
        // The second shape is also identical at both revisions:
        // config/tests/fixtures/effective-vllm-golden.json:146-166.
        let profiles = [
            ("registered", historical_registered_profile()),
            (
                "golden",
                json!({
                    "args": ["--max-model-len", "4096"],
                    "build_fingerprint": "vllm-build-1",
                    "engine": "vllm",
                    "env": {"RUST_LOG": "info"},
                    "executable": "/bin/true",
                    "log_policy": {"max_file_bytes": "16MiB", "retained_files": 3},
                    "revision": 7,
                    "security": {
                        "credential_ref": "secret://engine-key",
                        "deep_park": "enabled"
                    }
                }),
            ),
        ];
        for (name, profile) in profiles {
            for (host, with_policy) in lab.hosts.iter().zip([false, true]) {
                let mut source = document(json!({}));
                source["runtime_profiles"] = json!({name: profile.clone()});
                if !with_policy {
                    source.as_object_mut().unwrap().remove("resource_policy");
                }
                let inventory = historical_profile_inventory(&source);
                let verdict = publish(&lab.state, host, &inventory);
                assert!(
                    verdict.is_ok(),
                    "historical {name}, resource_policy={with_policy}: {verdict:?}"
                );
                let owner = lab.state.lock().unwrap();
                let saved = owner.store().host_publication(host).unwrap().unwrap();
                assert_eq!(saved.fingerprint, inventory.policy_fingerprint);
                assert_eq!(
                    serde_json::from_str::<Value>(&saved.config_json).unwrap(),
                    source
                );
                assert!(eligible(&inventory));
            }
        }
    }

    // T03 T68: SPEC R01, ADR 0038 amendment. A profile for an engine this
    // release does not know is skipped, not refused for lacking this release's
    // typed fields, whether or not the publication carries a
    // `resource_policy`; only the profile this release can run is approved.
    #[test]
    fn an_unknown_engine_profile_is_skipped_with_and_without_resource_policy() {
        let lab = Hosts::new();
        for (host, with_policy) in lab.hosts.iter().zip([false, true]) {
            let mut source = document(json!({}));
            source["runtime_profiles"] = json!({
                "registered": historical_registered_profile(),
                "later": {"engine": "later-engine", "build_fingerprint": "later-build-1"},
            });
            if !with_policy {
                source.as_object_mut().unwrap().remove("resource_policy");
            }
            let inventory = historical_profile_inventory(&source);
            let verdict = publish(&lab.state, host, &inventory);
            assert!(
                verdict.is_ok(),
                "resource_policy={with_policy}: {verdict:?}"
            );
            let owner = lab.state.lock().unwrap();
            let saved = owner.store().host_publication(host).unwrap().unwrap();
            let approved: Value = serde_json::from_str(&saved.config_json).unwrap();
            assert_eq!(
                approved["runtime_profiles"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>(),
                ["registered"],
                "resource_policy={with_policy}"
            );
        }
    }

    // T03 T34: SPEC §§4.2, 8.1, 12. Incomplete runtime profiles are refused
    // identically whether or not the publication carries a `resource_policy`,
    // naming the same error code and field path and leaving prior publications
    // untouched.
    #[test]
    fn incomplete_available_profile_publication_is_independent_of_resource_policy() {
        let lab = Hosts::new();
        for omitted in [
            &["revision"][..],
            &["revision", "args", "env", "log_policy"][..],
        ] {
            let mut profile = historical_registered_profile();
            for field in omitted {
                assert!(profile.as_object_mut().unwrap().remove(*field).is_some());
            }
            let mut source = document(json!({}));
            source["runtime_profiles"] = json!({"available-vllm": profile});
            let policy = source
                .as_object_mut()
                .unwrap()
                .remove("resource_policy")
                .unwrap();

            let before_without = lab
                .state
                .lock()
                .unwrap()
                .store()
                .host_publication(&lab.hosts[0])
                .unwrap()
                .unwrap();
            let without_policy = historical_profile_inventory(&source);
            let err_without = publish(&lab.state, &lab.hosts[0], &without_policy).unwrap_err();
            let after_without = lab
                .state
                .lock()
                .unwrap()
                .store()
                .host_publication(&lab.hosts[0])
                .unwrap()
                .unwrap();
            assert_eq!(after_without.config_json, before_without.config_json);
            assert_eq!(after_without.fingerprint, before_without.fingerprint);

            let profiles = source["runtime_profiles"].clone();
            source["resource_policy"] = policy;
            assert_eq!(source["runtime_profiles"], profiles);
            let local = keystone_config::remote_resources::local_host_document(&source).unwrap();
            let error = keystone_config::effective::normalize_host_policy(&local).unwrap_err();
            assert_eq!(
                error.code,
                keystone_config::ConfigErrorCode::MissingRequired
            );
            assert_eq!(error.path, "host.runtime_profiles.available-vllm.revision");
            let expected_reason = Some(format!("{} at {}", error.code, error.path));

            let before_with = lab
                .state
                .lock()
                .unwrap()
                .store()
                .host_publication(&lab.hosts[1])
                .unwrap()
                .unwrap();
            let with_policy = historical_profile_inventory(&source);
            let err_with = publish(&lab.state, &lab.hosts[1], &with_policy).unwrap_err();
            let after_with = lab
                .state
                .lock()
                .unwrap()
                .store()
                .host_publication(&lab.hosts[1])
                .unwrap()
                .unwrap();
            assert_eq!(after_with.config_json, before_with.config_json);
            assert_eq!(after_with.fingerprint, before_with.fingerprint);

            assert_eq!(err_without.reason, expected_reason);
            assert_eq!(err_with.reason, expected_reason);
            assert_eq!(err_without.reason, err_with.reason);
        }
    }

    // T68 T33 (SPEC R01; ADR 0038): raw inventories still decode, but TRT
    // alone grants no placement; an unrelated runnable profile still does.
    #[test]
    fn a_held_out_inventory_profile_never_grants_eligibility() {
        let mut host = document(json!({}));
        let mut held = host["runtime_profiles"]["local"].clone();
        held["engine"] = json!("tensorrt-llm");
        held["security"]["deep_park"] = json!("disabled");
        host["runtime_profiles"]["held"] = held;
        let mut inventory = ReportInventory {
            approved_host_config_json: host.to_string(),
            profiles: vec![keystone_protocol::pb::RuntimeProfileStatus {
                name: "held".into(),
                build_fingerprint: "0.32.0".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(!eligible(&inventory));
        inventory
            .profiles
            .push(keystone_protocol::pb::RuntimeProfileStatus {
                name: "local".into(),
                build_fingerprint: "0.32.0".into(),
                ..Default::default()
            });
        assert!(eligible(&inventory));
    }

    // T68 T33 (SPEC R01; ADR 0038): a peer's fingerprint authenticates its
    // source, not its filtered approval. Live updates remain fenced and may
    // add runnable profiles beside historical TRT without reapproving TRT.
    #[test]
    fn live_republication_fences_the_source_but_updates_filtered_approval() {
        let lab = Hosts::new();
        let host = &lab.hosts[0];
        let mut original = document(json!({}));
        let mut held = original["runtime_profiles"]["local"].clone();
        held["engine"] = json!("tensorrt-llm");
        held["security"]["deep_park"] = json!("disabled");
        original["runtime_profiles"]["held"] = held;
        let inventory = |document: &Value| ReportInventory {
            approved_host_config_json: document.to_string(),
            policy_fingerprint: keystone_config::remote_resources::policy_fingerprint(document),
            host_boot_id: "boot-a".into(),
            ..Default::default()
        };
        let previous = inventory(&original);
        {
            let o = lab.state.lock().unwrap();
            o.store()
                .publish_host_configuration(&keystone_store::host_publication::HostPublication {
                    host_id: host.clone(),
                    config_json: original.to_string(),
                    boot_id: "boot-a".into(),
                    fingerprint: previous.policy_fingerprint.clone(),
                    received_at_ms: 1000,
                })
                .unwrap();
        }
        let mut updated = original.clone();
        updated["runtime_profiles"]["other"] = original["runtime_profiles"]["local"].clone();
        let next = inventory(&updated);
        republish(&lab.state, host, &next, &previous).unwrap();
        assert!(republish(&lab.state, host, &previous, &previous).is_err());
        let o = lab.state.lock().unwrap();
        let saved = o.store().host_publication(host).unwrap().unwrap();
        let approved: Value = serde_json::from_str(&saved.config_json).unwrap();
        assert!(approved["runtime_profiles"].get("held").is_none());
        assert!(approved["runtime_profiles"].get("other").is_some());
        assert_eq!(
            saved.fingerprint,
            keystone_config::remote_resources::policy_fingerprint(&approved)
        );
        assert_eq!(
            o.store()
                .host_publication_source(host)
                .unwrap()
                .unwrap()
                .fingerprint,
            next.policy_fingerprint
        );
    }

    fn identity(role: &str, pid: u32) -> ProcessIdentity {
        ProcessIdentity {
            role: role.into(),
            pid,
            boot_id: "boot".into(),
            start_ticks: u64::from(pid) * 10,
        }
    }

    // T58 / ADR 0044 §5: a stale removal fence withholds publication, not
    // the reconciliation channel; once verified refusal clears it, retry works.
    #[test]
    fn fenced_startup_publication_is_distinguishable_and_retryable() {
        let lab = Hosts::new();
        let host = &lab.hosts[0];
        let mut config = document(json!({}));
        config["runtime_profiles"]["local"]["executable"] =
            json!("/home/me/install/prefix/bin/python");
        let now = keystone_protocol::now_unix_ms();
        let inventory = ReportInventory {
            domains: vec![keystone_protocol::pb::DomainObservation {
                domain_id: "unified".into(),
                kind: "system".into(),
                capacity_bytes: 128 << 30,
                available_bytes: 100 << 30,
                observed_at_unix_ms: now,
                ..Default::default()
            }],
            approved_host_config_json: config.to_string(),
            host_boot_id: "restarted".into(),
            policy_fingerprint: keystone_config::remote_resources::policy_fingerprint(&config),
            ..Default::default()
        };
        lab.sql.execute(
            "INSERT INTO engine_install_uninstall_claims(host_id,operation_id,directory,digest) VALUES(?1,'install','/home/me/install','remove-digest')",
            [host],
        ).unwrap();
        let refusal = publish(&lab.state, host, &inventory).unwrap_err();
        assert_eq!(refusal.reason.as_deref(), Some("installation_fenced"));
        // T68 T58: a held-out raw profile cannot misattribute another
        // publication refusal to a fence ignored by the runnable document.
        let mut held_out = config.clone();
        held_out["runtime_profiles"]["local"]["engine"] = json!("tensorrt-llm");
        let mut rejected = inventory.clone();
        rejected.approved_host_config_json = held_out.to_string();
        rejected.policy_fingerprint =
            keystone_config::remote_resources::policy_fingerprint(&held_out);
        lab.sql
            .execute(
                "UPDATE enrolled_hosts SET revoked=1 WHERE host_id=?1",
                [host],
            )
            .unwrap();
        let unrelated = publish(&lab.state, host, &rejected).unwrap_err();
        assert_ne!(unrelated.reason.as_deref(), Some("installation_fenced"));
        lab.sql
            .execute(
                "UPDATE enrolled_hosts SET revoked=0 WHERE host_id=?1",
                [host],
            )
            .unwrap();
        lab.state
            .lock()
            .unwrap()
            .store()
            .release_engine_uninstall(host, "install", "remove-digest")
            .unwrap();
        publish(&lab.state, host, &inventory).unwrap();
    }

    impl Hosts {
        fn new() -> Self {
            let dir = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
            std::fs::set_permissions(
                dir.path(),
                <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
            )
            .unwrap();
            let state = Arc::new(Mutex::new(
                crate::OwnedCoordinatorState::open(dir.path()).unwrap(),
            ));
            let sql = rusqlite::Connection::open(dir.path().join("srv.sqlite3")).unwrap();
            let hosts = NAMES.map(|name| {
                let owner = state.lock().unwrap();
                let store = owner.store();
                // Hex digests distinct per host (its name's last letter) and kind.
                let digest = |kind: char| format!("{kind}{}", name[6..].repeat(63));
                let invitation = digest('1');
                store
                    .create_host_invitation(&invitation, name, 100, 0)
                    .unwrap();
                let host = store
                    .redeem_host_invitation(
                        &keystone_store::enrollment::Redemption {
                            invitation_digest: invitation,
                            transaction_id: format!("tx-{name}"),
                            host_name: name.into(),
                            key_digest: digest('2'),
                            csr_digest: "d".repeat(64),
                        },
                        1,
                        |id| {
                            Ok(keystone_store::enrollment::CertificateRecord {
                                host_id: id.into(),
                                fingerprint: digest('3'),
                                certificate_pem: "certificate".into(),
                                expires_unix: 500,
                            })
                        },
                    )
                    .unwrap()
                    .host_id;
                store
                    .record_host_version(
                        &host,
                        &keystone_store::host_versions::HostVersion {
                            binary_version: keystone_protocol::version::BINARY_VERSION.into(),
                            compatibility: "supported".into(),
                            reason: String::new(),
                            capabilities: ["engine_groups", "lmcache", "retention"]
                                .map(String::from)
                                .to_vec(),
                            recorded_at_ms: 1,
                        },
                    )
                    .unwrap();
                host
            });
            let mut lab = Self {
                _dir: dir,
                state,
                sql,
                hosts,
                deployment: String::new(),
            };
            for host in lab.hosts.clone() {
                lab.publish(&host, json!({}));
            }
            lab.deployment = lab.deploy_ready();
            lab
        }

        /// `host` publishes the golden document with `settings` at its root.
        fn publish(&self, host: &str, settings: Value) {
            let document = document(settings);
            let config =
                keystone_config::remote_roles::HostConfig::parse(&document.to_string()).unwrap();
            let now = keystone_protocol::now_unix_ms();
            let inventory = ReportInventory {
                domains: vec![keystone_protocol::pb::DomainObservation {
                    domain_id: "unified".into(),
                    kind: "system".into(),
                    observed_bytes: 100 << 30,
                    observed_at_unix: now / 1000,
                    capacity_bytes: 128 << 30,
                    available_bytes: 100 << 30,
                    observed_at_unix_ms: now,
                    ..Default::default()
                }],
                approved_host_config_json: config.document.to_string(),
                host_boot_id: "boot".into(),
                policy_fingerprint: keystone_config::remote_resources::policy_fingerprint(
                    &config.document,
                ),
                ..Default::default()
            };
            publish(&self.state, host, &inventory).unwrap();
        }

        /// One instance on each host, each Ready with its LMCache server.
        fn deploy_ready(&self) -> String {
            use keystone_scheduler::residency::AdmissionContext;
            let owner = self.state.lock().unwrap();
            let store = owner.store();
            let now = keystone_protocol::now_unix_ms();
            let targets: Vec<_> = self
                .hosts
                .iter()
                .zip(NAMES)
                .map(|(host, name)| {
                    let trusted = keystone_config::remote_resources::scope_host_document(
                        host,
                        &document(json!({})),
                    )
                    .unwrap();
                    let policy = store.resource_policy(host).unwrap().unwrap();
                    keystone_store::managed_configuration::HostTarget {
                        host_id: host.clone(),
                        host_name: name.into(),
                        trusted_host:
                            keystone_config::effective::compose_current_resource_controls(
                                &trusted,
                                &policy.context,
                                &policy.controls,
                            )
                            .unwrap(),
                        scoped: true,
                        observations: Vec::new(),
                    }
                })
                .collect();
            let golden: Value = serde_json::from_str(include_str!(
                "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
            ))
            .unwrap();
            let mut config = golden["input"]["deployment"].clone();
            config.as_object_mut().unwrap().remove("host");
            config["devices"] = json!([{ "sharing": "shared" }]);
            for phase in ["cold", "ready", "parking", "wake"] {
                config["resources"][phase]["devices"] = json!([{ "sharing": "shared" }]);
            }
            config["placement"] = json!({ "hosts": NAMES });
            config["instances"] = json!(2);
            config["residency"] = json!("restart_only");
            config["lmcache_pool"] = json!("1GiB");
            let receipt = store
                .create_managed_configuration_on_hosts(
                    owner.session(),
                    "owner",
                    "deploy",
                    &json!({ "config": config }).to_string(),
                    &targets,
                    &[],
                    now,
                )
                .unwrap();
            let id = receipt.deployment_id;
            store
                .accept_scoped_start_command(
                    owner.session(),
                    "owner",
                    &id,
                    keystone_store::ordinary_lifecycle::placement::StartScope::All,
                    receipt.revision,
                    "start",
                    now,
                    now + 120_000,
                    None,
                )
                .unwrap();
            let planned: Vec<(String, String)> = self
                .sql
                .prepare(
                    "SELECT s.id,i.host_id FROM lifecycle_steps s
                       JOIN runtime_bindings b ON b.id=s.binding_id
                       JOIN deployment_instances i ON i.deployment_id=b.deployment_id
                        AND i.instance_index=b.instance_index
                      WHERE s.deployment_id=?1 AND s.state='planned' ORDER BY i.host_id",
                )
                .unwrap()
                .query_map([&id], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(
                planned.iter().map(|(_, h)| h.clone()).collect::<Vec<_>>(),
                {
                    let mut hosts = self.hosts.to_vec();
                    hosts.sort();
                    hosts
                }
            );
            for (n, (step, host)) in planned.into_iter().enumerate() {
                let policy = store.resource_policy(&host).unwrap().unwrap();
                let limits: Vec<_> = policy
                    .controls
                    .domains
                    .iter()
                    .map(|(domain, d)| keystone_domain::resources::MemoryLimit {
                        domain: domain.clone(),
                        managed_bytes: d.managed_limit,
                        free_reserve_bytes: d.free_reserve,
                        reserve_absorbs_unmanaged: false,
                        host_kv_bytes: d.host_kv_limit,
                        parked_bytes: d.parked_limit,
                    })
                    .collect();
                let observations = vec![keystone_domain::resources::MemoryObservation {
                    domain: keystone_config::remote_resources::ledger_key(
                        &host, "domain", "unified",
                    ),
                    capacity_bytes: 128 << 30,
                    available_bytes: 100 << 30,
                    sampled_at_ms: now,
                    outside_processes: None,
                }];
                let ttl = policy.controls.observation_ttl_ms;
                let (_, context) = store
                    .arm_initialize_with_context(
                        owner.session(),
                        &step,
                        AdmissionContext::new(
                            &observations,
                            &limits,
                            now,
                            ttl,
                            policy.controls.max_parked as usize,
                        ),
                    )
                    .unwrap();
                let context = context.unwrap();
                let grant = store.launch_lmcache_grant(&context.binding_id).unwrap();
                assert!(grant.is_some(), "LMCache is planned on {host}");
                let base = 100 + 10 * n as u32;
                let server = identity("lmcache", base + 5);
                let fence = keystone_store::lifecycle::DeploymentFence {
                    deployment_id: context.token.deployment_id.clone(),
                    revision: context.token.revision,
                    generation: context.token.generation,
                };
                store
                    .record_launch_identity(owner.session(), &fence, &context.binding_id, &server)
                    .unwrap();
                store
                    .record_launch_lmcache(
                        owner.session(),
                        &context.binding_id,
                        &keystone_store::ordinary_lifecycle::lmcache::LmcacheOutcome::On,
                        now,
                    )
                    .unwrap();
                let group = vec![
                    identity("api", base),
                    identity("worker-0", base + 1),
                    server,
                ];
                store
                    .record_owned_launch(
                        owner.session(),
                        &step,
                        &OwnedLaunchReceipt {
                            binding_id: context.binding_id.clone(),
                            incarnation: context.incarnation.clone(),
                            identities: group.clone(),
                            observed_at_ms: now,
                            receipt: "scripted host native model probe".into(),
                        },
                        now,
                    )
                    .unwrap();
                store
                    .complete_step(
                        owner.session(),
                        &step,
                        &CompletionEvidence {
                            token: context.token,
                            identities: group,
                            observed_at_ms: now,
                            control_receipt: Some("scripted host native model probe".into()),
                            milestones: vec![
                                Milestone::AllocationsRestored,
                                Milestone::WeightsUsable,
                                Milestone::CacheValid,
                                Milestone::ModelUsable,
                            ],
                        },
                        now,
                        ttl,
                    )
                    .unwrap();
            }
            id
        }

        /// The stops a retirement accepted for the instance on `host`.
        fn retirement_stops(&self, host: &str) -> i64 {
            self.sql
                .query_row(
                    "SELECT COUNT(DISTINCT o.id) FROM operations o
                       JOIN command_receipts r ON r.operation_id=o.id
                       JOIN lifecycle_steps s ON s.operation_id=o.id
                       JOIN runtime_bindings b ON b.id=s.binding_id
                       JOIN deployment_instances i ON i.deployment_id=b.deployment_id
                        AND i.instance_index=b.instance_index
                      WHERE o.deployment_id=?1 AND i.host_id=?2 AND o.kind='ordinary_cleanup'
                        AND r.principal_id=?3",
                    rusqlite::params![
                        self.deployment,
                        host,
                        keystone_store::ordinary_lifecycle::lmcache::RETIRE_PRINCIPAL
                    ],
                    |r| r.get(0),
                )
                .unwrap()
        }

        /// The reasons the relaunch pass owes the instance on `host` a start
        /// without LMCache.
        fn owed(&self, host: &str) -> Vec<String> {
            self.sql
                .prepare(
                    "SELECT m.reason FROM lmcache_relaunches m
                       JOIN deployment_instances i ON i.deployment_id=m.deployment_id
                        AND i.instance_index=m.instance_index
                      WHERE m.deployment_id=?1 AND i.host_id=?2",
                )
                .unwrap()
                .query_map([&self.deployment, &host.to_owned()], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        }

        /// The `lmcache_off` reasons journaled for the launch on `host`.
        fn off_events(&self, host: &str) -> Vec<String> {
            self.sql
                .prepare(
                    "SELECT json_extract(e.payload_json,'$.reason') FROM management_events e
                       JOIN launch_lmcache l ON l.binding_id=json_extract(e.payload_json,'$.binding_id')
                      WHERE e.kind='lmcache_off' AND e.deployment_id=?1 AND l.host_id=?2
                      ORDER BY e.sequence",
                )
                .unwrap()
                .query_map([&self.deployment, &host.to_owned()], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        }

        fn dispatch_open(&self, host: &str) -> bool {
            self.sql
                .query_row(
                    "SELECT dispatch_enabled=1 FROM deployment_instances
                      WHERE deployment_id=?1 AND host_id=?2",
                    [&self.deployment, &host.to_owned()],
                    |r| r.get(0),
                )
                .unwrap()
        }

        /// The step of the stop accepted for the instance on `host`.
        fn stop_step(&self, host: &str) -> String {
            self.sql
                .query_row(
                    "SELECT s.id FROM lifecycle_steps s
                       JOIN operations o ON o.id=s.operation_id AND o.kind='ordinary_cleanup'
                       JOIN runtime_bindings b ON b.id=s.binding_id
                       JOIN deployment_instances i ON i.deployment_id=b.deployment_id
                        AND i.instance_index=b.instance_index
                      WHERE s.deployment_id=?1 AND i.host_id=?2",
                    [&self.deployment, &host.to_owned()],
                    |r| r.get(0),
                )
                .unwrap()
        }
    }

    /// ADR 0033 §§9, 10 (lifecycle design §9): a host publishing
    /// `lmcache: off` has the Ready instance whose launch runs a server there
    /// stopped by the retirement principal and owed a start without LMCache
    /// (`host_off`, journaled once); the instance on the other host is
    /// untouched. Publishing the same settings again stops nothing more. A
    /// document that allows LMCache retires nothing.
    // T45 T10 T34
    #[test]
    fn publishing_lmcache_off_retires_that_hosts_servers_only() {
        let lab = Hosts::new();
        let [a, b] = lab.hosts.clone();
        lab.publish(&b, json!({"lmcache": "auto", "retention": "standard"}));
        for host in [&a, &b] {
            assert_eq!(lab.retirement_stops(host), 0);
            assert!(lab.owed(host).is_empty());
            assert!(lab.off_events(host).is_empty());
        }

        lab.publish(&a, json!({"lmcache": "off"}));
        assert_eq!(lab.retirement_stops(&a), 1);
        assert_eq!(lab.owed(&a), ["host_off"]);
        assert_eq!(lab.off_events(&a), ["host_off"]);
        assert!(
            !lab.dispatch_open(&a),
            "a stopping instance takes no traffic"
        );
        assert_eq!(lab.retirement_stops(&b), 0);
        assert!(lab.owed(&b).is_empty());
        assert!(lab.off_events(&b).is_empty());
        assert!(lab.dispatch_open(&b));

        // The host's next publication asks again: nothing more is stopped.
        lab.publish(&a, json!({"lmcache": "off"}));
        assert_eq!(lab.retirement_stops(&a), 1);
        assert_eq!(lab.owed(&a), ["host_off"]);
        assert_eq!(lab.off_events(&a), ["host_off"]);
        // Nothing is relaunched before the stop completed.
        let owner = lab.state.lock().unwrap();
        let store = owner.store();
        let now = keystone_protocol::now_unix_ms();
        assert!(store
            .relaunch_retired_lmcache(owner.session(), now, None)
            .unwrap()
            .is_empty());
        // The stop completes on the host's gone evidence; the relaunch pass
        // then starts the instance again there, planned without LMCache for
        // the host's reason, and later publications retire nothing more.
        let step = lab.stop_step(&a);
        let (_, cleanup) = store
            .arm_ordinary_cleanup_with_context(owner.session(), &step, now)
            .unwrap();
        let cleanup = cleanup.unwrap();
        let ttl = store
            .resource_policy(&a)
            .unwrap()
            .unwrap()
            .controls
            .observation_ttl_ms;
        store
            .complete_cleanup(
                owner.session(),
                &step,
                &keystone_domain::completion::CleanupEvidence {
                    binding_id: cleanup.binding_id,
                    incarnation: cleanup.incarnation,
                    identities: cleanup.identities,
                    observed_at_ms: now,
                    receipt: "scripted host observed the owned group gone".into(),
                },
                now,
                ttl,
            )
            .unwrap();
        let starts = store
            .relaunch_retired_lmcache(owner.session(), now, None)
            .unwrap();
        assert_eq!(starts.len(), 1);
        let plan = store
            .launch_lmcache(&starts[0].binding_id)
            .unwrap()
            .unwrap();
        assert!(
            matches!(
                &plan.planned,
                keystone_store::ordinary_lifecycle::lmcache::PlannedLmcache::Off(off)
                    if off.reason == keystone_config::lmcache::LmcacheOffReason::HostOff
            ),
            "{plan:?}"
        );
        let relaunched_on: String = lab
            .sql
            .query_row(
                "SELECT host_id FROM launch_lmcache WHERE binding_id=?1",
                [&starts[0].binding_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(relaunched_on, a);
        drop(owner);
        lab.publish(&a, json!({"lmcache": "off"}));
        assert_eq!(lab.retirement_stops(&a), 1);
    }

    /// ADR 0033 §§9, 10: `retention: zero` retires a host's servers as
    /// `lmcache: off` does, under its own reason; a document stating both
    /// names `host_off`, as a standalone role does.
    // T45 T10
    #[test]
    fn retention_zero_retires_too_and_host_off_names_both() {
        let lab = Hosts::new();
        let [a, b] = lab.hosts.clone();
        lab.publish(&a, json!({"retention": "zero"}));
        lab.publish(&b, json!({"lmcache": "off", "retention": "zero"}));
        assert_eq!(lab.retirement_stops(&a), 1);
        assert_eq!(lab.owed(&a), ["retention_zero"]);
        assert_eq!(lab.off_events(&a), ["retention_zero"]);
        assert_eq!(lab.retirement_stops(&b), 1);
        assert_eq!(lab.owed(&b), ["host_off"]);
        assert_eq!(lab.off_events(&b), ["host_off"]);
    }

    /// ADR 0033 §§6, 12 (lifecycle design §7): what a host's load report
    /// measured of its own launch's LMCache server is recorded for the
    /// revision on that host, max-merged; a sample naming another host's
    /// launch records nothing and never keeps that host's own report out.
    // T45 T14
    #[test]
    fn a_hosts_lmcache_samples_measure_its_own_launch_only() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        let lab = Hosts::new();
        let [a, b] = lab.hosts.clone();
        let launch = |host: &str| -> (String, i64) {
            lab.sql
                .query_row(
                    "SELECT s.id,l.generation FROM launch_lmcache l
                       JOIN lifecycle_steps s ON s.binding_id=l.binding_id
                       JOIN operations o ON o.id=s.operation_id AND o.kind='initialize'
                      WHERE l.deployment_id=?1 AND l.host_id=?2",
                    [&lab.deployment, &host.to_owned()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };
        let measured = || -> Vec<(String, i64, i64)> {
            lab.sql
                .prepare(
                    "SELECT host_id,overhead_bytes,device_bytes FROM lmcache_measurements
                      WHERE deployment_id=?1 ORDER BY host_id",
                )
                .unwrap()
                .query_map([&lab.deployment], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let sample = |(step, generation): &(String, i64), rss: u64, device: Option<u64>| {
            keystone_protocol::reports::LmcacheSample {
                deployment_id: lab.deployment.clone(),
                generation: *generation,
                owned_handle: step.clone(),
                sampled_at_ms: keystone_protocol::now_unix_ms(),
                scrape_ok: true,
                used_bytes: None,
                usage_ppm: None,
                inflight_bytes: None,
                alloc_failures: None,
                lookups: None,
                hits: None,
                l2_bytes: None,
                rss_bytes: Some(rss),
                device_bytes: device,
            }
        };
        let (on_a, on_b) = (launch(&a), launch(&b));
        let authority = crate::enrollment::EnrollmentAuthority::new(
            lab.state.clone(),
            keystone_agent::identity::CertificateAuthority::generate(100).unwrap(),
        );
        authority.record_lmcache_samples(&a, &[sample(&on_b, GIB + 900 * MIB, Some(400 * MIB))]);
        assert!(measured().is_empty());
        authority.record_lmcache_samples(&b, &[sample(&on_b, GIB + 600 * MIB, Some(300 * MIB))]);
        let mi = |bytes: u64| bytes as i64;
        assert_eq!(measured(), [(b.clone(), mi(600 * MIB), mi(300 * MIB))]);
        // Smaller does not lower it; a larger figure grows on its own.
        authority.record_lmcache_samples(&b, &[sample(&on_b, GIB + 500 * MIB, Some(200 * MIB))]);
        authority.record_lmcache_samples(&b, &[sample(&on_b, GIB + 800 * MIB, None)]);
        // ADR 0033 A1: no GPU reading records zero, which keeps the device
        // allowance (`charge_measured`).
        authority.record_lmcache_samples(&a, &[sample(&on_a, GIB + 100 * MIB, None)]);
        let mut expected = vec![
            (a.clone(), mi(100 * MIB), 0),
            (b.clone(), mi(800 * MIB), mi(300 * MIB)),
        ];
        expected.sort();
        assert_eq!(measured(), expected);
    }
}
