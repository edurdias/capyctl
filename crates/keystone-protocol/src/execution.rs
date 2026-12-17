//! A fail-closed typed boundary; generated protobuf messages confer no authority.
//! This validates shape only. The authenticated agent's durable acceptance path
//! must recompute the canonical payload digest, fence generations and deduplicate
//! command identities before acknowledging or performing any effect.
use crate::pb;
use keystone_domain::completion::{is_lmcache_role, LMCACHE_ROLE};
use keystone_domain::disk_tables::CheckpointTables;
use keystone_domain::gguf::{GgufFacts, GgufKv, GgufKvRefusal, GgufKvShape};
use keystone_domain::group::{
    CommandIdentity, GroupEngine, GroupIdentityError, GroupPlan, GroupTopology, MemberKey,
    MemberPlan, MemberRole,
};
use keystone_domain::member_weights::CheckpointLayout;

/// SPEC §§3, 7, 13: only local approved profile resolution may render a launch.
/// The server supplies immutable requests and a grant identity, never native argv.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SingleLaunchPlan {
    pub deployment_config: String,
    pub profile_name: String,
    pub checkpoint_fingerprint: String,
    pub host_policy_fingerprint: String,
    pub binding_id: String,
    pub incarnation: String,
    pub grant_id: String,
    pub service_port: u16,
    pub issued_at_ms: i64,
    pub coordinator_session_id: String,
    /// ADR 0014 §7 (WE3): the recorded checkpoint digest the host must measure
    /// before launching or waking this launch. Empty only in a command
    /// journaled before WE3, which may be adopted but never launched or woken.
    pub checkpoint_digest: String,
    /// ADR 0014 §5: the weights bytes the server resolved this revision with,
    /// so both sides resolve the same memory request.
    pub checkpoint_weights_bytes: Option<i64>,
    /// ADR 0014 A25 / T52: the observed unified capacity frozen into the
    /// fixed-share charge. Retained claims must not shrink after a restart.
    pub unified_total_bytes: Option<i64>,
    /// Owner decision 2026-09-23: the startup peak the server reserves for
    /// this launch from arm until Ready. The host charges it for the launch's
    /// starting phase instead of its own placeholder, never below the steady
    /// request it resolves itself.
    pub startup_bytes: Option<i64>,
    /// ADR 0019 §3: on a discrete GPU whose startup peak the server measured
    /// per memory domain, the startup charge on host RAM (the system domain);
    /// with it, `startup_bytes` is the charge on the card (the device domain).
    /// The host charges each on its own domain, never below the steady charge
    /// it resolves there itself.
    pub startup_host_bytes: Option<i64>,
    /// ADR 0014 amendment A16: the hybrid state slot the server resolved this
    /// revision with, beside the weights.
    pub checkpoint_state_slot_bytes: Option<i64>,
    /// ADR 0028 §5 (amendment of 2026-10-07): the checkpoint layout the
    /// server resolved a group member's share of the weights with.
    pub checkpoint_layout: Option<CheckpointLayout>,
    /// ADR 0014 amendment A20 (owner decision 2026-10-09): the checkpoint's
    /// tables the server resolved with when the engine keeps them on disk.
    pub checkpoint_tables: Option<CheckpointTables>,
    /// ADR 0029 §9: the GGUF facts the server resolved a llama.cpp revision
    /// with.
    pub checkpoint_gguf: Option<GgufFacts>,
    /// ADR 0033 §§3, 6, 7: the LMCache server the store planned for this
    /// launch, its leased ports and its charge. `None` when the store planned
    /// LMCache off (and in every command from a server that predates it).
    pub lmcache: Option<LmcacheGrant>,
    /// ADR 0035 §§2, 11: the host-local device ids (`gpuN`) of a launch on
    /// several GPUs of one host, in rank order (rank r on the r-th GPU),
    /// distinct. Empty for a launch on one GPU (encoded exactly as before).
    pub devices: Vec<String>,
    /// ADR 0019 §§3–4, #225; ADR 0017 §3: derive a vLLM discrete request
    /// from weights plus KV, without the historical 75% card floor. False
    /// preserves pre-0.2.0 derivation and encodes no new field or digest bytes.
    /// True is sent only to a host declaring `vllm_device_request_no_floor`.
    pub vllm_device_request_no_floor: bool,
}

/// ADR 0033 §§3, 6, 7: one launch's LMCache server as the store planned it:
/// the two loopback ports it leased from the host's endpoint range, and the
/// charge it reserved beside the engine, which the host lays over the
/// launch's footprint with `keystone_config::lmcache::apply_charge` so both
/// sides reserve the same bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LmcacheGrant {
    pub rpc_port: u16,
    pub http_port: u16,
    /// The L1 pool, a whole number of GiB, at least 1 GiB.
    pub pool_bytes: i64,
    pub overhead_bytes: i64,
    pub device_bytes: i64,
    /// The engine KV the server keeps mapped while a `restart_only` park has
    /// stopped its engine (charged in the parked phase only).
    pub held_kv_bytes: i64,
}

impl LmcacheGrant {
    /// The grant from the wire, if every field is in range: two distinct
    /// nonzero ports, neither the engine's `service_port`; a whole-GiB pool
    /// of at least 1 GiB; no negative figure.
    pub fn from_wire(grant: &pb::LmcacheGrant, service_port: u32) -> Option<Self> {
        const GIB: i64 = keystone_config::lmcache::GIB as i64;
        let port = |port: u32| u16::try_from(port).ok().filter(|port| *port != 0);
        let rpc_port = port(grant.rpc_port)?;
        let http_port = port(grant.http_port)?;
        (rpc_port != http_port
            && u32::from(rpc_port) != service_port
            && u32::from(http_port) != service_port
            && grant.pool_bytes >= GIB
            && grant.pool_bytes % GIB == 0
            && grant.overhead_bytes >= 0
            && grant.device_bytes >= 0
            && grant.held_kv_bytes >= 0)
            .then_some(Self {
                rpc_port,
                http_port,
                pool_bytes: grant.pool_bytes,
                overhead_bytes: grant.overhead_bytes,
                device_bytes: grant.device_bytes,
                held_kv_bytes: grant.held_kv_bytes,
            })
    }

    pub fn to_wire(&self) -> pb::LmcacheGrant {
        pb::LmcacheGrant {
            rpc_port: self.rpc_port.into(),
            http_port: self.http_port.into(),
            pool_bytes: self.pool_bytes,
            overhead_bytes: self.overhead_bytes,
            device_bytes: self.device_bytes,
            held_kv_bytes: self.held_kv_bytes,
        }
    }

    /// ADR 0033 §6: the charge the store reserved, for `apply_charge`.
    pub fn charge(&self) -> keystone_config::lmcache::LmcacheCharge {
        keystone_config::lmcache::LmcacheCharge {
            pool_bytes: self.pool_bytes,
            overhead_bytes: self.overhead_bytes,
            device_bytes: self.device_bytes,
            held_kv_bytes: self.held_kv_bytes,
        }
    }
}
/// ADR 0014 §7: an empty digest (pre-WE3 journal) or a canonical one; weights
/// only alongside a digest, and never negative.
fn recorded_checkpoint_ok(digest: &str, weights: Option<i64>) -> bool {
    (digest.is_empty() || keystone_config::effective::is_checkpoint_digest(digest))
        && weights.is_none_or(|bytes| bytes >= 0 && !digest.is_empty())
}

/// ADR 0028 §5: a checkpoint layout from the wire, if every field is in range.
pub fn layout_from_wire(layout: &pb::CheckpointLayout) -> Option<CheckpointLayout> {
    let layout = CheckpointLayout {
        sharded_bytes: layout.sharded_bytes,
        layer_count: layout.layer_count,
        largest_layer_bytes: layout.largest_layer_bytes,
    };
    layout.is_valid().then_some(layout)
}

/// ADR 0028 §5: a checkpoint layout on the wire.
pub fn layout_to_wire(layout: &CheckpointLayout) -> pb::CheckpointLayout {
    pb::CheckpointLayout {
        sharded_bytes: layout.sharded_bytes,
        layer_count: layout.layer_count,
        largest_layer_bytes: layout.largest_layer_bytes,
    }
}

/// ADR 0014 amendment A20: checkpoint tables from the wire, if every field is
/// in range.
pub fn tables_from_wire(tables: &pb::CheckpointTables) -> Option<CheckpointTables> {
    let tables = CheckpointTables {
        bytes: tables.bytes,
        count: tables.count,
        sharded_bytes: tables.sharded_bytes,
        resident_largest_layer_bytes: tables.resident_largest_layer_bytes,
    };
    tables.is_valid().then_some(tables)
}

/// ADR 0014 amendment A20: checkpoint tables on the wire.
pub fn tables_to_wire(tables: &CheckpointTables) -> pb::CheckpointTables {
    pb::CheckpointTables {
        bytes: tables.bytes,
        count: tables.count,
        sharded_bytes: tables.sharded_bytes,
        resident_largest_layer_bytes: tables.resident_largest_layer_bytes,
    }
}
/// ADR 0029 §9: GGUF facts from the wire, if every field is in range. A
/// pending header is never measured, so never on the wire.
pub fn gguf_from_wire(gguf: &pb::CheckpointGguf) -> Option<GgufFacts> {
    let kv = match gguf.kv.as_str() {
        "attention" => GgufKv::Attention(GgufKvShape {
            layers: gguf.layers,
            k_values: gguf.k_values,
            v_values: gguf.v_values,
            v_values_padded: gguf.v_values_padded,
        }),
        code => {
            if gguf.layers != 0
                || gguf.k_values != 0
                || gguf.v_values != 0
                || gguf.v_values_padded != 0
            {
                return None;
            }
            GgufKv::Refused(GgufKvRefusal::from_code(code)?)
        }
    };
    let facts = GgufFacts {
        weights_bytes: gguf.weights_bytes,
        training_context: (gguf.training_context > 0).then_some(gguf.training_context),
        kv,
    };
    facts.is_valid().then_some(facts)
}

/// ADR 0029 §9: GGUF facts on the wire.
pub fn gguf_to_wire(gguf: &GgufFacts) -> pb::CheckpointGguf {
    let mut wire = pb::CheckpointGguf {
        weights_bytes: gguf.weights_bytes,
        training_context: gguf.training_context.unwrap_or(0),
        ..Default::default()
    };
    match gguf.kv {
        GgufKv::Attention(shape) => {
            wire.kv = "attention".into();
            wire.layers = shape.layers;
            wire.k_values = shape.k_values;
            wire.v_values = shape.v_values;
            wire.v_values_padded = shape.v_values_padded;
        }
        GgufKv::Refused(refusal) => wire.kv = refusal.code().into(),
        GgufKv::Pending => wire.kv = "pending".into(),
    }
    wire
}

/// ADR 0034 §4: one of B and C as the wire carries a known value: positive
/// and within the store's integers.
fn pool_basis_value(value: u64) -> Option<u64> {
    (value > 0 && i64::try_from(value).is_ok()).then_some(value)
}

/// ADR 0034 §4: B and C a host reported with its checkpoint sizing or
/// digest, `None` when either is unknown (zero, and from an older host).
pub fn pool_basis_from_wire(
    evidence: &pb::CheckpointDigestEvidence,
) -> Option<keystone_config::lmcache::PoolBasis> {
    Some(keystone_config::lmcache::PoolBasis {
        bytes_per_token: pool_basis_value(evidence.kv_bytes_per_token)?,
        context_tokens: pool_basis_value(evidence.pool_context_tokens)?,
    })
}

/// ADR 0034 §4: B and C on the wire as `(kv_bytes_per_token,
/// pool_context_tokens)`; both zero when the host could not compute them,
/// or either is out of range.
pub fn pool_basis_to_wire(
    basis: Result<keystone_config::lmcache::PoolBasis, String>,
) -> (u64, u64) {
    basis
        .ok()
        .and_then(|basis| {
            Some((
                pool_basis_value(basis.bytes_per_token)?,
                pool_basis_value(basis.context_tokens)?,
            ))
        })
        .unwrap_or((0, 0))
}

impl TryFrom<pb::SingleLaunchPlan> for SingleLaunchPlan {
    type Error = GroupIdentityError;
    fn try_from(plan: pb::SingleLaunchPlan) -> Result<Self, Self::Error> {
        Self::decode(plan, false)
    }
}
impl SingleLaunchPlan {
    /// The wire plan, validated. ADR 0028 §8 (ruling R29): a group member's
    /// launch (`group_member`) may name no service port, as a worker serves
    /// nothing; every other field is held to the single-rank rules.
    fn decode(plan: pb::SingleLaunchPlan, group_member: bool) -> Result<Self, GroupIdentityError> {
        fn ulid(value: &str) -> bool {
            value.len() == 26
                && value
                    .bytes()
                    .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
                && value.as_bytes()[0] <= b'7'
        }
        if plan.deployment_config.len() > 24 * 1024
            || plan.profile_name.trim().is_empty()
            || plan.profile_name.len() > 256
            || plan.checkpoint_fingerprint.trim().is_empty()
            || plan.checkpoint_fingerprint.len() > 256
            || plan.host_policy_fingerprint.len() != 64
            || !plan
                .host_policy_fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !ulid(&plan.coordinator_session_id)
            || !ulid(&plan.binding_id)
            || !ulid(&plan.incarnation)
            || !ulid(&plan.grant_id)
            || (plan.service_port == 0 && !group_member)
            || plan.issued_at_unix_ms < 0
            || !recorded_checkpoint_ok(&plan.checkpoint_digest, plan.checkpoint_weights_bytes)
            || plan.startup_bytes.is_some_and(|bytes| bytes <= 0)
            || plan.unified_total_bytes.is_some_and(|bytes| bytes <= 0)
            // ADR 0019 §3: the host RAM charge only beside the card's.
            || plan
                .startup_host_bytes
                .is_some_and(|bytes| bytes <= 0 || plan.startup_bytes.is_none())
            || plan
                .checkpoint_state_slot_bytes
                .is_some_and(|bytes| bytes <= 0 || plan.checkpoint_digest.is_empty())
            // ADR 0028 §5: a layout only beside the weights it splits.
            || plan.checkpoint_layout.as_ref().is_some_and(|layout| {
                layout_from_wire(layout).is_none() || plan.checkpoint_weights_bytes.is_none()
            })
            // ADR 0014 amendment A20: tables likewise.
            || plan.checkpoint_tables.as_ref().is_some_and(|tables| {
                tables_from_wire(tables).is_none() || plan.checkpoint_weights_bytes.is_none()
            })
            // ADR 0029 §9: GGUF facts likewise.
            || plan.checkpoint_gguf.as_ref().is_some_and(|gguf| {
                gguf_from_wire(gguf).is_none() || plan.checkpoint_weights_bytes.is_none()
            })
            // ADR 0033 §§3, 6: a grant in range; a group member never has one
            // (ADR 0033 §2: no LMCache with a topology).
            || plan.lmcache.as_ref().is_some_and(|grant| {
                group_member || LmcacheGrant::from_wire(grant, plan.service_port).is_none()
            })
            // ADR 0035 §§2, 12: two or more distinct `gpuN` ids, never for a
            // group member (a group keeps one device per host).
            || (!plan.devices.is_empty() && (group_member || !local_devices_ok(&plan.devices)))
        {
            return Err(GroupIdentityError);
        }
        let config = keystone_config::parse_strict(
            keystone_config::ConfigKind::Deployment,
            &plan.deployment_config,
        )
        .map_err(|_| GroupIdentityError)?;
        Ok(Self {
            deployment_config: serde_json::to_string(&config).map_err(|_| GroupIdentityError)?,
            profile_name: plan.profile_name,
            checkpoint_fingerprint: plan.checkpoint_fingerprint,
            host_policy_fingerprint: plan.host_policy_fingerprint,
            binding_id: plan.binding_id,
            incarnation: plan.incarnation,
            grant_id: plan.grant_id,
            service_port: plan
                .service_port
                .try_into()
                .map_err(|_| GroupIdentityError)?,
            issued_at_ms: plan.issued_at_unix_ms,
            coordinator_session_id: plan.coordinator_session_id,
            checkpoint_digest: plan.checkpoint_digest,
            checkpoint_weights_bytes: plan.checkpoint_weights_bytes,
            unified_total_bytes: plan.unified_total_bytes,
            startup_bytes: plan.startup_bytes,
            startup_host_bytes: plan.startup_host_bytes,
            checkpoint_state_slot_bytes: plan.checkpoint_state_slot_bytes,
            checkpoint_layout: plan.checkpoint_layout.as_ref().and_then(layout_from_wire),
            checkpoint_tables: plan.checkpoint_tables.as_ref().and_then(tables_from_wire),
            checkpoint_gguf: plan.checkpoint_gguf.as_ref().and_then(gguf_from_wire),
            lmcache: plan
                .lmcache
                .as_ref()
                .and_then(|grant| LmcacheGrant::from_wire(grant, plan.service_port)),
            devices: plan.devices,
            vllm_device_request_no_floor: plan.vllm_device_request_no_floor,
        })
    }
    fn to_wire(&self) -> pb::SingleLaunchPlan {
        pb::SingleLaunchPlan {
            deployment_config: keystone_config::parse_strict(
                keystone_config::ConfigKind::Deployment,
                &self.deployment_config,
            )
            .ok()
            .and_then(|value| serde_json::to_string(&value).ok())
            .unwrap_or_else(|| self.deployment_config.clone()),
            profile_name: self.profile_name.clone(),
            checkpoint_fingerprint: self.checkpoint_fingerprint.clone(),
            host_policy_fingerprint: self.host_policy_fingerprint.clone(),
            binding_id: self.binding_id.clone(),
            incarnation: self.incarnation.clone(),
            grant_id: self.grant_id.clone(),
            service_port: self.service_port.into(),
            issued_at_unix_ms: self.issued_at_ms,
            coordinator_session_id: self.coordinator_session_id.clone(),
            checkpoint_digest: self.checkpoint_digest.clone(),
            checkpoint_weights_bytes: self.checkpoint_weights_bytes,
            unified_total_bytes: self.unified_total_bytes,
            startup_bytes: self.startup_bytes,
            startup_host_bytes: self.startup_host_bytes,
            checkpoint_state_slot_bytes: self.checkpoint_state_slot_bytes,
            checkpoint_layout: self.checkpoint_layout.as_ref().map(layout_to_wire),
            checkpoint_tables: self.checkpoint_tables.as_ref().map(tables_to_wire),
            checkpoint_gguf: self.checkpoint_gguf.as_ref().map(gguf_to_wire),
            lmcache: self.lmcache.as_ref().map(LmcacheGrant::to_wire),
            devices: self.devices.clone(),
            vllm_device_request_no_floor: self.vllm_device_request_no_floor,
        }
    }
}

/// ADR 0035 §§1, 2: a launch's device list: at least two and at most 64
/// (ADR 0028's largest dimension) distinct host-local `gpuN` ids.
pub fn local_devices_ok(devices: &[String]) -> bool {
    let distinct: std::collections::BTreeSet<&String> = devices.iter().collect();
    (2..=64).contains(&devices.len())
        && distinct.len() == devices.len()
        && devices.iter().all(|device| {
            device.strip_prefix("gpu").is_some_and(|n| {
                !n.is_empty() && n.len() <= 4 && n.bytes().all(|b| b.is_ascii_digit())
            })
        })
}

/// ADR 0014 §7 (WE3): measure one deployment's checkpoint on its host. Like a
/// launch plan it carries the deployment document, never a path: the host
/// locates the checkpoint from its own approved model store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DigestCheckpointPlan {
    pub deployment_config: String,
    pub host_policy_fingerprint: String,
    /// The recorded or declared digest the result is compared with, if any.
    pub expected_digest: Option<String>,
    /// Owner decision 2026-09-23 (solo first start): size the weight files
    /// only (a stat walk, no hashing); the answer is `sized`.
    pub size_only: bool,
}
impl TryFrom<pb::DigestCheckpointRequest> for DigestCheckpointPlan {
    type Error = GroupIdentityError;
    fn try_from(plan: pb::DigestCheckpointRequest) -> Result<Self, Self::Error> {
        if plan.deployment_config.len() > 24 * 1024
            || plan.host_policy_fingerprint.len() != 64
            || !plan
                .host_policy_fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !(plan.expected_digest.is_empty()
                || keystone_config::effective::is_checkpoint_digest(&plan.expected_digest))
        {
            return Err(GroupIdentityError);
        }
        let config = keystone_config::parse_strict(
            keystone_config::ConfigKind::Deployment,
            &plan.deployment_config,
        )
        .map_err(|_| GroupIdentityError)?;
        Ok(Self {
            deployment_config: serde_json::to_string(&config).map_err(|_| GroupIdentityError)?,
            host_policy_fingerprint: plan.host_policy_fingerprint,
            expected_digest: (!plan.expected_digest.is_empty()).then_some(plan.expected_digest),
            size_only: plan.size_only,
        })
    }
}
impl DigestCheckpointPlan {
    fn to_wire(&self) -> pb::DigestCheckpointRequest {
        pb::DigestCheckpointRequest {
            deployment_config: keystone_config::parse_strict(
                keystone_config::ConfigKind::Deployment,
                &self.deployment_config,
            )
            .ok()
            .and_then(|value| serde_json::to_string(&value).ok())
            .unwrap_or_else(|| self.deployment_config.clone()),
            host_policy_fingerprint: self.host_policy_fingerprint.clone(),
            expected_digest: self.expected_digest.clone().unwrap_or_default(),
            size_only: self.size_only,
        }
    }
}

/// ADR 0008 (additive): materialize one deployment's declared remote model
/// source on its host, or report on it. Like a digest request it carries the
/// deployment document, never a path or a secret; the host checks its own
/// model-source policy. `source_key` is derived from the document, never
/// taken from the wire, and binds the result to the source it answers for.
///
/// Amendment 2026-10-08: a plan's document names exactly one source, as its
/// `model.source`, and carries no `model.draft`; a deployment's drafter is
/// requested by a plan of its own ([`Self::for_draft`]). A host of any
/// version that executes MaterializeSource therefore fetches and verifies
/// either source unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterializeSourcePlan {
    pub deployment_config: String,
    pub host_policy_fingerprint: String,
    pub source_key: String,
}
impl MaterializeSourcePlan {
    /// A plan for the weights `deployment_config` names, which must be a
    /// valid remote source. `None` otherwise.
    pub fn new(deployment_config: &str, host_policy_fingerprint: &str) -> Option<Self> {
        Self::naming(deployment_config, host_policy_fingerprint, false)
    }
    /// ADR 0008 amendment 2026-10-08: a plan for the drafter
    /// `deployment_config` declares (`model.draft`), which must be a valid
    /// remote source. `None` otherwise.
    pub fn for_draft(deployment_config: &str, host_policy_fingerprint: &str) -> Option<Self> {
        Self::naming(deployment_config, host_policy_fingerprint, true)
    }
    /// Every plan a deployment needs before a launch: its weights', then its
    /// drafter's, each when remote.
    pub fn all(deployment_config: &str, host_policy_fingerprint: &str) -> Vec<Self> {
        [false, true]
            .into_iter()
            .filter_map(|draft| Self::naming(deployment_config, host_policy_fingerprint, draft))
            .collect()
    }
    /// The plan whose document names the weights, or the drafter in their
    /// place, without the drafter's declaration.
    fn naming(deployment_config: &str, host_policy_fingerprint: &str, draft: bool) -> Option<Self> {
        let mut config = keystone_config::parse_strict(
            keystone_config::ConfigKind::Deployment,
            deployment_config,
        )
        .ok()?;
        let model = config.get_mut("model")?.as_object_mut()?;
        let declared = model.remove("draft");
        if draft {
            model.remove("path");
            model.insert("source".into(), declared?);
        }
        Self::try_from(pb::MaterializeSourceRequest {
            deployment_config: serde_json::to_string(&config).ok()?,
            host_policy_fingerprint: host_policy_fingerprint.into(),
        })
        .ok()
    }
    /// The declared source this plan names.
    pub fn source(&self) -> Option<keystone_config::model_source::ModelSource> {
        let value: serde_json::Value = serde_json::from_str(&self.deployment_config).ok()?;
        remote_source(&value)
    }
    fn to_wire(&self) -> pb::MaterializeSourceRequest {
        pb::MaterializeSourceRequest {
            deployment_config: self.deployment_config.clone(),
            host_policy_fingerprint: self.host_policy_fingerprint.clone(),
        }
    }
}
/// The deployment's remote `model.source`, validated; `None` for a local one.
fn remote_source(
    deployment: &serde_json::Value,
) -> Option<keystone_config::model_source::ModelSource> {
    let source: keystone_config::model_source::ModelSource =
        serde_json::from_value(deployment.get("model")?.get("source")?.clone()).ok()?;
    (source.is_remote() && source.validate().is_ok()).then_some(source)
}
impl TryFrom<pb::MaterializeSourceRequest> for MaterializeSourcePlan {
    type Error = GroupIdentityError;
    fn try_from(plan: pb::MaterializeSourceRequest) -> Result<Self, Self::Error> {
        if plan.deployment_config.len() > 24 * 1024
            || plan.host_policy_fingerprint.len() != 64
            || !plan
                .host_policy_fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(GroupIdentityError);
        }
        let config = keystone_config::parse_strict(
            keystone_config::ConfigKind::Deployment,
            &plan.deployment_config,
        )
        .map_err(|_| GroupIdentityError)?;
        let source = remote_source(&config).ok_or(GroupIdentityError)?;
        Ok(Self {
            deployment_config: serde_json::to_string(&config).map_err(|_| GroupIdentityError)?,
            host_policy_fingerprint: plan.host_policy_fingerprint,
            source_key: source.store_key().ok_or(GroupIdentityError)?,
        })
    }
}

/// SPEC §13.3: the most an engine log tail carries, request and answer alike.
pub const MAX_ENGINE_LOG_TAIL_BYTES: u32 = 256 * 1024;

/// SPEC §13.3 / T21 (additive): read the bounded, redacted end of one
/// retained launch's engine log. It names the launch by its incarnation,
/// never a path; the host derives the log from its own log directory and
/// answers only for a launch it still claims for the command's deployment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineLogTailPlan {
    pub incarnation: String,
    /// 1 ..= [`MAX_ENGINE_LOG_TAIL_BYTES`].
    pub max_bytes: u32,
}
impl EngineLogTailPlan {
    fn to_wire(&self) -> pb::EngineLogTailRequest {
        pb::EngineLogTailRequest {
            incarnation: self.incarnation.clone(),
            max_bytes: self.max_bytes,
        }
    }
}
/// An incarnation as the store issues it (a ULID): a short run of ASCII
/// letters and digits, so it is one file name and never a path.
pub fn is_incarnation(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64 && value.bytes().all(|b| b.is_ascii_alphanumeric())
}
impl TryFrom<pb::EngineLogTailRequest> for EngineLogTailPlan {
    type Error = GroupIdentityError;
    fn try_from(plan: pb::EngineLogTailRequest) -> Result<Self, Self::Error> {
        if !is_incarnation(&plan.incarnation)
            || plan.max_bytes == 0
            || plan.max_bytes > MAX_ENGINE_LOG_TAIL_BYTES
        {
            return Err(GroupIdentityError);
        }
        Ok(Self {
            incarnation: plan.incarnation,
            max_bytes: plan.max_bytes,
        })
    }
}

/// ADR 0032 §3: the `expected_state` an AbortRequest's identity carries. An
/// abort holds for a serving launch whatever its instance is doing (Ready,
/// or draining before a stop), so it names its own tag rather than a state.
pub const ABORT_REQUEST_STATE: &str = "abort_request";

/// ADR 0032 §1, §2: Keystone's request ID as the router issues it, a ULID in
/// its canonical text: 26 characters of Crockford base32 (upper case, no
/// I, L, O or U), the first at most `7` so it fits 128 bits. The host
/// ingress and the AbortRequest action take nothing else, so the ID that
/// becomes SGLang's `rid` is never free text.
pub fn is_request_id(value: &str) -> bool {
    value.len() == 26
        && value.as_bytes()[0] <= b'7'
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b.is_ascii_uppercase() && !b"ILOU".contains(&b)))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberAction {
    Prepare(GroupPlan),
    /// ADR 0028 §8 (ruling R29): launch this host's member of a group plan.
    /// `member` is this host's own launch of it, carried as a single-rank
    /// launch is (deployment document, binding, incarnation, grant, checkpoint
    /// facts); the host resolves and renders it from its own policy and the
    /// plan's group arguments.
    Launch {
        plan: GroupPlan,
        member: SingleLaunchPlan,
    },
    LaunchSingle(SingleLaunchPlan),
    Inspect,
    /// SPEC §§6.1, 13.2: terminate one owned launch and report its processes'
    /// presence. ADR 0016: `recorded` carries the identities the server
    /// recorded for the launch. A host whose journal knows the handle acts on
    /// its own record only; one with no record of it (a lost journal) never
    /// signals anything and only observes these identities, so the launch can
    /// still be settled on gone evidence by identity, and never released
    /// while any of them is alive.
    Terminate {
        owned_handle: String,
        recorded: Vec<keystone_domain::completion::ProcessIdentity>,
    },
    CloseIngress,
    /// SPEC §§6.1, 13.2: re-prove model readiness of one retained launch with a
    /// fresh native probe, after a session loss cleared its readiness authority.
    /// It names the launch by its owned handle and can never launch or release.
    ///
    /// ADR 0028 §9 (decided 2026-10-06): with `max_tokens`, the completion
    /// probe instead: one completion at temperature 0 of at most that many
    /// tokens against the retained launch, on loopback with its own key, whose
    /// generated token ids the result carries (`probe_tokens`). `None` is the
    /// readiness probe and encodes and digests exactly as before.
    ///
    /// ADR 0030 §4 (additive): with `decision`, the decision probe of a
    /// decisions launch: the host's agent sends the deployment's fixed
    /// `/v1/systemone` decision request to the retained launch on loopback with
    /// its own key, and the result carries the answer in `probe_decision`.
    /// It never carries `max_tokens`. `false` is the readiness or completion
    /// probe and encodes and digests exactly as before.
    ///
    /// ADR 0036 §§5, 6 (additive): with `embedding`, the embedding probe of
    /// an embeddings launch: the host's agent sends the fixed
    /// `/v1/embeddings` probe request to the retained launch on loopback with
    /// its own key, and the result carries the vector in `probe_embedding`.
    /// It never carries `max_tokens` or `decision`. `false` encodes and
    /// digests exactly as before.
    Probe {
        owned_handle: String,
        max_tokens: Option<u32>,
        decision: bool,
        embedding: bool,
        /// ADR 0041 §4: the fixed extraction probe, never a chat fallback.
        extraction: bool,
    },
    /// SPEC §§9.1, 10 (protocol version 2): park one retained, drained launch in
    /// place. The process group and its reservation stay owned; a park never
    /// launches, releases or proves a usable model.
    Park {
        owned_handle: String,
    },
    /// SPEC §§6.1, 9.1 (protocol version 2): restore one parked launch in place.
    /// Only a fresh native probe after the restore may claim a usable model.
    ///
    /// ADR 0014 §7, owner decision 5 (2026-09-22): `checkpoint_digest` is the
    /// digest the server recorded for the launch's revision, or empty. A launch
    /// journaled before WE3 has none in its plan and is woken against this one;
    /// a launch whose plan records one must be sent the same or none.
    Restore {
        owned_handle: String,
        checkpoint_digest: String,
    },
    /// ADR 0014 §7 (WE3, protocol version 2, additive): measure one
    /// deployment's checkpoint. Read-only: it never launches, releases or
    /// changes anything, and its result carries only digest evidence.
    DigestCheckpoint(DigestCheckpointPlan),
    /// ADR 0008 (additive): materialize (or report on) one deployment's
    /// declared remote model source. It never launches, releases or reserves
    /// engine resources; the store bytes a download reserves are the host's
    /// own filesystem accounting. Its result carries only source evidence.
    MaterializeSource(MaterializeSourcePlan),
    /// SPEC §13.3 / T21 (additive): read the bounded, redacted end of one
    /// retained launch's engine log. Read-only; its result carries only the
    /// tail evidence.
    EngineLogTail(EngineLogTailPlan),
    /// ADR 0032 §3 (additive): ask the engine of the retained launch
    /// `owned_handle` (its launch command id) to abort the request whose
    /// Keystone request ID is `request_id` (SGLang's `rid`). The identity's
    /// deployment, member, profile and generation must be the launch's own;
    /// the host posts the abort on the engine's loopback port with the
    /// launch's key, never through its ingress. It records nothing; its
    /// answer is never evidence that the request ended.
    AbortRequest {
        owned_handle: String,
        request_id: String,
    },
}

impl MemberAction {
    /// The single-rank launch plan a launch action carries: a LaunchSingle's
    /// own, or a group Launch's member launch (ADR 0028 §8). `None` for any
    /// other action.
    pub fn launch_plan(&self) -> Option<&SingleLaunchPlan> {
        match self {
            Self::LaunchSingle(plan) | Self::Launch { member: plan, .. } => Some(plan),
            _ => None,
        }
    }

    /// The group plan of a group Launch; `None` for any other action.
    pub fn group_launch(&self) -> Option<&GroupPlan> {
        match self {
            Self::Launch { plan, .. } => Some(plan),
            _ => None,
        }
    }
}

/// ADR 0028 §8 (ruling R29): whether `member` is a coherent launch of the
/// member `key` names in `plan`: that member's profile, its recorded
/// checkpoint (the group plan records the checkpoint digest) and its leased
/// port, the head's service port or none on a worker.
pub fn group_member_launch_ok(
    plan: &GroupPlan,
    key: &MemberKey,
    member: &SingleLaunchPlan,
) -> bool {
    plan.members().iter().any(|m| {
        m.member == *key
            && m.profile_name == member.profile_name
            && !member.checkpoint_digest.is_empty()
            && m.checkpoint_fingerprint == member.checkpoint_digest
            && member.service_port == m.service_port.unwrap_or(0)
    })
}

/// The most recorded process identities one Terminate may carry.
pub const MAX_RECORDED_PROCESSES: usize = 64;

/// ADR 0016: a Terminate's recorded identities are bounded, well formed and
/// distinct, like the process observations a result may carry.
fn recorded_processes(
    wire: Vec<pb::RecordedProcess>,
) -> Result<Vec<keystone_domain::completion::ProcessIdentity>, GroupIdentityError> {
    if wire.len() > MAX_RECORDED_PROCESSES {
        return Err(GroupIdentityError);
    }
    let mut seen = std::collections::BTreeSet::new();
    wire.into_iter()
        .map(|p| {
            if p.pid == 0
                || p.start_ticks == 0
                || p.start_ticks > i64::MAX as u64
                || p.role.is_empty()
                || p.role.len() > 64
                || p.boot_id.is_empty()
                || p.boot_id.len() > 64
                || !seen.insert((p.pid, p.boot_id.clone(), p.start_ticks))
            {
                return Err(GroupIdentityError);
            }
            Ok(keystone_domain::completion::ProcessIdentity {
                role: p.role,
                pid: p.pid,
                boot_id: p.boot_id,
                start_ticks: p.start_ticks,
            })
        })
        .collect()
}

/// Owned handles name a retained launch; they are bounded and never blank.
fn owned_handle_ok(handle: &str) -> bool {
    !handle.trim().is_empty() && handle.len() <= 4096
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberCommand {
    pub identity: CommandIdentity,
    pub action: MemberAction,
}
impl TryFrom<pb::GroupLaunchPlan> for GroupPlan {
    type Error = GroupIdentityError;
    // ADR 0028 §14: every field is decoded from the wire and the plan is
    // validated by `GroupPlan::new`; nothing is assumed. A legacy group entry
    // without role or engine is refused: no production path sent a group Launch
    // before ADR 0028.
    fn try_from(plan: pb::GroupLaunchPlan) -> Result<Self, Self::Error> {
        let port = |value: u32| -> Result<Option<u16>, GroupIdentityError> {
            match value {
                0 => Ok(None),
                value => value.try_into().map(Some).map_err(|_| GroupIdentityError),
            }
        };
        let members = plan
            .members
            .into_iter()
            .map(|m| {
                Ok(MemberPlan {
                    member: MemberKey {
                        host_id: m.host_id,
                        member_id: m.member_id,
                    },
                    rank: m.rank,
                    role: match m.role.as_str() {
                        "head" => MemberRole::Head,
                        "worker" => MemberRole::Worker,
                        _ => return Err(GroupIdentityError),
                    },
                    profile_name: m.profile_name,
                    profile_fingerprint: m.profile_fingerprint,
                    checkpoint_fingerprint: m.checkpoint_fingerprint,
                    model_path: m.model_path,
                    devices: m.devices,
                    peer_address: m.peer_address.parse().map_err(|_| GroupIdentityError)?,
                    // A worker serves no API; the wire writes its port as zero.
                    service_port: port(m.service_port)?,
                    worker_port: port(m.worker_port)?,
                })
            })
            .collect::<Result<Vec<_>, GroupIdentityError>>()?;
        let engine = match plan.engine.as_str() {
            "vllm" => GroupEngine::Vllm,
            "sglang" => GroupEngine::Sglang,
            "tensorfold" => GroupEngine::Tensorfold,
            _ => return Err(GroupIdentityError),
        };
        Self::new(
            engine,
            members,
            GroupTopology {
                tensor_parallel: plan.tensor_parallel,
                pipeline_parallel: plan.pipeline_parallel,
                local_ranks: plan.local_ranks,
            },
            plan.rendezvous_port
                .try_into()
                .map_err(|_| GroupIdentityError)?,
            plan.generation,
        )
    }
}
impl TryFrom<pb::ServerToAgent> for MemberCommand {
    type Error = GroupIdentityError;
    fn try_from(message: pb::ServerToAgent) -> Result<Self, Self::Error> {
        // SPEC §13.3: arbitrary argv/env and legacy messages are never execution authority.
        let Some(pb::server_to_agent::Msg::ExecuteMember(command)) = message.msg else {
            return Err(GroupIdentityError);
        };
        let id = command.identity.ok_or(GroupIdentityError)?;
        if id.protocol_version != crate::COMMAND_ENCODING_VERSION {
            return Err(GroupIdentityError);
        }
        let identity = CommandIdentity {
            controller_id: id.controller_id,
            member: MemberKey {
                host_id: id.host_id,
                member_id: id.member_id,
            },
            deployment_id: id.deployment_id,
            operation_id: id.operation_id,
            command_id: id.command_id,
            step_id: id.step_id,
            generation: id.generation,
            revision: id.revision,
            deadline_ms: id.deadline_unix_ms,
            expected_state: id.expected_state,
            profile_fingerprint: id.profile_fingerprint,
            payload_digest: id
                .payload_digest
                .try_into()
                .map_err(|_| GroupIdentityError)?,
            instance_index: id.instance_index,
        };
        identity.validate()?;
        use pb::execute_member::Action;
        let restore_digest = command.restore_checkpoint_digest;
        let recorded = recorded_processes(command.terminate_recorded_processes)?;
        if !recorded.is_empty() && !matches!(command.action, Some(Action::TerminateOwnedHandle(_)))
        {
            return Err(GroupIdentityError);
        }
        if !(restore_digest.is_empty()
            || keystone_config::effective::is_checkpoint_digest(&restore_digest))
            || (!restore_digest.is_empty()
                && !matches!(command.action, Some(Action::RestoreOwnedHandle(_))))
        {
            return Err(GroupIdentityError);
        }
        // ADR 0028 §8 (ruling R29): a group Launch carries this host's member
        // launch; nothing else does.
        let mut member_launch = command.group_member_launch;
        if member_launch.is_some() != matches!(command.action, Some(Action::Launch(_))) {
            return Err(GroupIdentityError);
        }
        // ADR 0028 §9 (decided 2026-10-06): a completion probe's token bound
        // rides a probe only, and is bounded; zero is the readiness probe.
        let mut probe_max_tokens =
            (command.probe_max_tokens != 0).then_some(command.probe_max_tokens);
        if probe_max_tokens.is_some_and(|tokens| tokens > MAX_PROBE_TOKENS)
            || (probe_max_tokens.is_some()
                && !matches!(command.action, Some(Action::ProbeOwnedHandle(_))))
        {
            return Err(GroupIdentityError);
        }
        // ADR 0030 §4: the decision flag rides a probe only, never a completion
        // probe.
        if command.probe_decision
            && (probe_max_tokens.is_some()
                || !matches!(command.action, Some(Action::ProbeOwnedHandle(_))))
        {
            return Err(GroupIdentityError);
        }
        // ADR 0036 §§5, 6: the embedding flag rides a probe only, never a
        // completion or decision probe.
        if command.probe_embedding
            && (probe_max_tokens.is_some()
                || command.probe_decision
                || !matches!(command.action, Some(Action::ProbeOwnedHandle(_))))
        {
            return Err(GroupIdentityError);
        }
        let probe_decision = command.probe_decision;
        let probe_embedding = command.probe_embedding;
        // ADR 0041 §4: extraction is an exclusive probe action.
        if command.probe_extraction
            && (probe_max_tokens.is_some()
                || probe_decision
                || probe_embedding
                || !matches!(command.action, Some(Action::ProbeOwnedHandle(_))))
        {
            return Err(GroupIdentityError);
        }
        let probe_extraction = command.probe_extraction;
        let action = match command.action.ok_or(GroupIdentityError)? {
            Action::Prepare(plan) => MemberAction::Prepare(plan.try_into()?),
            Action::Launch(plan) => MemberAction::Launch {
                plan: plan.try_into()?,
                member: SingleLaunchPlan::decode(
                    member_launch.take().ok_or(GroupIdentityError)?,
                    true,
                )?,
            },
            Action::LaunchSingle(plan) => MemberAction::LaunchSingle(plan.try_into()?),
            Action::Inspect(true) => MemberAction::Inspect,
            Action::TerminateOwnedHandle(owned_handle) if owned_handle_ok(&owned_handle) => {
                MemberAction::Terminate {
                    owned_handle,
                    recorded,
                }
            }
            Action::CloseIngress(true) => MemberAction::CloseIngress,
            Action::ProbeOwnedHandle(owned_handle) if owned_handle_ok(&owned_handle) => {
                MemberAction::Probe {
                    owned_handle,
                    max_tokens: probe_max_tokens.take(),
                    decision: probe_decision,
                    embedding: probe_embedding,
                    extraction: probe_extraction,
                }
            }
            Action::ParkOwnedHandle(owned_handle) if owned_handle_ok(&owned_handle) => {
                MemberAction::Park { owned_handle }
            }
            Action::RestoreOwnedHandle(owned_handle) if owned_handle_ok(&owned_handle) => {
                MemberAction::Restore {
                    owned_handle,
                    checkpoint_digest: restore_digest,
                }
            }
            Action::DigestCheckpoint(plan) => MemberAction::DigestCheckpoint(plan.try_into()?),
            Action::MaterializeSource(plan) => MemberAction::MaterializeSource(plan.try_into()?),
            Action::EngineLogTail(plan) => MemberAction::EngineLogTail(plan.try_into()?),
            Action::AbortRequest(abort)
                if owned_handle_ok(&abort.owned_handle) && is_request_id(&abort.request_id) =>
            {
                MemberAction::AbortRequest {
                    owned_handle: abort.owned_handle,
                    request_id: abort.request_id,
                }
            }
            // SPEC §13.1, T34: an action this build does not know (including a
            // newer peer's field, which decodes as no action) is never guessed.
            _ => return Err(GroupIdentityError),
        };
        if let MemberAction::Prepare(plan) | MemberAction::Launch { plan, .. } = &action {
            if !plan.members().iter().any(|m| {
                m.member == identity.member && m.profile_fingerprint == identity.profile_fingerprint
            }) {
                return Err(GroupIdentityError);
            }
        }
        if let MemberAction::Launch { plan, member } = &action {
            if !group_member_launch_ok(plan, &identity.member, member) {
                return Err(GroupIdentityError);
            }
        }
        if let Some(plan) = action.launch_plan() {
            if plan.issued_at_ms >= identity.deadline_ms {
                return Err(GroupIdentityError);
            }
        }
        Ok(Self { identity, action })
    }
}

impl MemberCommand {
    /// SPEC §13.1: a stable typed encoding for the durable command journal.
    /// Members are ordered by rank; no map ordering or raw argv can alter it.
    pub fn to_wire(&self) -> pb::ExecuteMember {
        use pb::execute_member::Action;
        let identity = &self.identity;
        pb::ExecuteMember {
            identity: Some(pb::CommandIdentity {
                controller_id: identity.controller_id.clone(),
                host_id: identity.member.host_id.clone(),
                member_id: identity.member.member_id.clone(),
                deployment_id: identity.deployment_id.clone(),
                operation_id: identity.operation_id.clone(),
                command_id: identity.command_id.clone(),
                step_id: identity.step_id.clone(),
                generation: identity.generation,
                revision: identity.revision,
                deadline_unix_ms: identity.deadline_ms,
                payload_digest: identity.payload_digest.to_vec(),
                expected_state: identity.expected_state.clone(),
                profile_fingerprint: identity.profile_fingerprint.clone(),
                protocol_version: crate::COMMAND_ENCODING_VERSION.into(),
                // ADR 0013 §5: zero is not encoded, so instance 0 keeps the
                // exact digest every earlier command was journaled with.
                instance_index: identity.instance_index,
            }),
            action: Some(match &self.action {
                MemberAction::Prepare(plan) => Action::Prepare(group_wire(plan)),
                MemberAction::Launch { plan, .. } => Action::Launch(group_wire(plan)),
                MemberAction::LaunchSingle(plan) => Action::LaunchSingle(plan.to_wire()),
                MemberAction::Inspect => Action::Inspect(true),
                MemberAction::Terminate { owned_handle, .. } => {
                    Action::TerminateOwnedHandle(owned_handle.clone())
                }
                MemberAction::CloseIngress => Action::CloseIngress(true),
                MemberAction::Probe { owned_handle, .. } => {
                    Action::ProbeOwnedHandle(owned_handle.clone())
                }
                MemberAction::Park { owned_handle } => {
                    Action::ParkOwnedHandle(owned_handle.clone())
                }
                MemberAction::Restore { owned_handle, .. } => {
                    Action::RestoreOwnedHandle(owned_handle.clone())
                }
                MemberAction::DigestCheckpoint(plan) => Action::DigestCheckpoint(plan.to_wire()),
                MemberAction::MaterializeSource(plan) => Action::MaterializeSource(plan.to_wire()),
                MemberAction::EngineLogTail(plan) => Action::EngineLogTail(plan.to_wire()),
                MemberAction::AbortRequest {
                    owned_handle,
                    request_id,
                } => Action::AbortRequest(pb::AbortRequestCommand {
                    owned_handle: owned_handle.clone(),
                    request_id: request_id.clone(),
                }),
            }),
            restore_checkpoint_digest: match &self.action {
                MemberAction::Restore {
                    checkpoint_digest, ..
                } => checkpoint_digest.clone(),
                _ => String::new(),
            },
            terminate_recorded_processes: match &self.action {
                MemberAction::Terminate { recorded, .. } => recorded
                    .iter()
                    .map(|p| pb::RecordedProcess {
                        role: p.role.clone(),
                        pid: p.pid,
                        boot_id: p.boot_id.clone(),
                        start_ticks: p.start_ticks,
                    })
                    .collect(),
                _ => Vec::new(),
            },
            group_member_launch: match &self.action {
                MemberAction::Launch { member, .. } => Some(member.to_wire()),
                _ => None,
            },
            // ADR 0028 §9: zero (the readiness probe) is not encoded.
            probe_max_tokens: match &self.action {
                MemberAction::Probe { max_tokens, .. } => max_tokens.unwrap_or(0),
                _ => 0,
            },
            // ADR 0030 §4: false (every other probe) is not encoded.
            probe_decision: matches!(self.action, MemberAction::Probe { decision: true, .. }),
            // ADR 0036 §§5, 6: false (every other probe) is not encoded.
            probe_embedding: matches!(
                self.action,
                MemberAction::Probe {
                    embedding: true,
                    ..
                }
            ),
            // ADR 0041 §4: false is omitted, preserving existing digests.
            probe_extraction: matches!(
                self.action,
                MemberAction::Probe {
                    extraction: true,
                    ..
                }
            ),
            // ADR 0037 §6: the trace context is envelope, never command: the
            // typed command (journaled and digested) never carries one.
            trace_parent: String::new(),
        }
    }

    /// Digest all immutable identity and action fields, excluding the digest
    /// field itself. This binds content; it supplies no authentication or grant.
    pub fn canonical_digest(&self) -> [u8; 32] {
        use prost::Message;
        use sha2::{Digest, Sha256};
        let mut wire = self.to_wire();
        if let Some(identity) = &mut wire.identity {
            identity.payload_digest.clear();
        }
        let mut digest = Sha256::new();
        digest.update(b"keystone/member-command/v1\0");
        digest.update(wire.encode_to_vec());
        digest.finalize().into()
    }

    /// Revalidate public in-process values as well as the content digest.
    /// The agent must separately authenticate, fence and durably deduplicate.
    pub fn verify_digest(&self) -> Result<(), GroupIdentityError> {
        Self::try_from(pb::ServerToAgent {
            msg: Some(pb::server_to_agent::Msg::ExecuteMember(self.to_wire())),
        })?;
        if self.identity.payload_digest != self.canonical_digest() {
            return Err(GroupIdentityError);
        }
        Ok(())
    }
}

/// ADR 0037 §6: a lifecycle command as a host receives it: the typed command,
/// exactly as [`MemberCommand::try_from`] decodes it, and the envelope's
/// trace context. The context is not part of the command: the command's
/// digest, its journal record and its replay never carry it, so a command
/// replayed after a restart has none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TracedCommand {
    pub command: MemberCommand,
    /// The server step's W3C `traceparent`, when the envelope carried a
    /// well-formed one; a malformed value is ignored, never an error.
    pub trace_parent: Option<String>,
}

impl TryFrom<pb::ServerToAgent> for TracedCommand {
    type Error = GroupIdentityError;
    fn try_from(mut message: pb::ServerToAgent) -> Result<Self, Self::Error> {
        let trace_parent = match &mut message.msg {
            Some(pb::server_to_agent::Msg::ExecuteMember(command)) => {
                Some(std::mem::take(&mut command.trace_parent)).filter(|t| is_traceparent(t))
            }
            _ => None,
        };
        Ok(Self {
            command: MemberCommand::try_from(message)?,
            trace_parent,
        })
    }
}

/// ADR 0037 §6: a version-00 W3C `traceparent` as the server writes it:
/// `00-<32 hex>-<16 hex>-<2 hex>`, lowercase, neither ID all zeros.
pub fn is_traceparent(value: &str) -> bool {
    let bytes = value.as_bytes();
    let hex = |range: std::ops::Range<usize>| {
        bytes[range.clone()]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
            && bytes[range].iter().any(|b| *b != b'0')
    };
    bytes.len() == 55
        && bytes.starts_with(b"00-")
        && bytes[35] == b'-'
        && bytes[52] == b'-'
        && hex(3..35)
        && hex(36..52)
        && bytes[53..55]
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

fn group_wire(plan: &GroupPlan) -> pb::GroupLaunchPlan {
    let mut members: Vec<_> = plan.members().iter().collect();
    members.sort_by_key(|member| member.rank);
    pb::GroupLaunchPlan {
        members: members
            .into_iter()
            .map(|member| pb::GroupMemberPlan {
                host_id: member.member.host_id.clone(),
                member_id: member.member.member_id.clone(),
                rank: member.rank,
                profile_name: member.profile_name.clone(),
                profile_fingerprint: member.profile_fingerprint.clone(),
                checkpoint_fingerprint: member.checkpoint_fingerprint.clone(),
                devices: member.devices.clone(),
                peer_address: member.peer_address.to_string(),
                service_port: member.service_port.unwrap_or(0).into(),
                role: match member.role {
                    MemberRole::Head => "head",
                    MemberRole::Worker => "worker",
                }
                .into(),
                model_path: member.model_path.clone(),
                worker_port: member.worker_port.unwrap_or(0).into(),
            })
            .collect(),
        rendezvous_port: plan.rendezvous_port().into(),
        engine: plan.engine().as_str().into(),
        tensor_parallel: plan.topology().tensor_parallel,
        pipeline_parallel: plan.topology().pipeline_parallel,
        local_ranks: plan.topology().local_ranks,
        generation: plan.generation(),
    }
}

/// ADR 0014 amendment A12: the most kernel build spans one launch reports.
pub const MAX_KERNEL_BUILDS: usize = 64;

/// ADR 0037 §7: the states a LaunchSingle result reports for its engine
/// tracing: `on`, or why it is off
/// (`keystone_adapters::engine_tracing::TracingOutcome::code`).
pub const ENGINE_TRACING_STATES: [&str; 6] = [
    "on",
    "host_off",
    "engine_unsupported",
    "not_installed",
    "group",
    "retention_zero",
];

/// ADR 0028 §9 (decided 2026-10-06): the most tokens a completion probe may
/// ask for. Readiness asks for 1 and the wake canary for 8; the probe stays a
/// short, bounded request either way.
pub const MAX_PROBE_TOKENS: u32 = 64;

/// Owner decision 2026-10-09: the longest generated text a completion probe
/// result may carry, in bytes (the adapters' `completion_probe::MAX_TEXT`).
pub const PROBE_TEXT_MAX_BYTES: usize = 4096;

/// ADR 0030 §4: the most options a decision probe's answer may carry.
pub const DECISION_PROBE_MAX_OPTIONS: usize = 16;

/// ADR 0030 §4: the longest option name in a decision probe's answer, in bytes.
pub const DECISION_PROBE_OPTION_MAX_BYTES: usize = 64;

/// ADR 0030 §4: the version of the fixed decision probe this protocol knows.
pub const DECISION_PROBE_VERSION: u32 = 1;

/// ADR 0036 §§5, 6: the version of the fixed embedding probe this protocol
/// knows (the adapters' `embedding_probe::VERSION`).
pub const EMBEDDING_PROBE_VERSION: u32 = 1;

/// ADR 0036 §§5, 6: the longest vector an embedding probe's answer may carry.
/// The largest model ADR 0036 qualifies answers 4096 values; the bound keeps
/// a result small (256 KiB of float32) whatever a host relays.
pub const EMBEDDING_PROBE_MAX_DIMENSION: usize = 65_536;

/// ADR 0030 §4: a decision probe's answer is well-formed: this probe version,
/// 1..=16 unique, non-empty, bounded option names, each probability finite
/// within [0, 1], and the choice one of the options.
fn decision_evidence_ok(evidence: &pb::DecisionProbeEvidence) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    evidence.probe_version == DECISION_PROBE_VERSION
        && (1..=DECISION_PROBE_MAX_OPTIONS).contains(&evidence.probabilities.len())
        && evidence.probabilities.iter().all(|p| {
            !p.option.is_empty()
                && p.option.len() <= DECISION_PROBE_OPTION_MAX_BYTES
                && p.probability.is_finite()
                && (0.0..=1.0).contains(&p.probability)
                && seen.insert(p.option.as_str())
        })
        && seen.contains(evidence.choice.as_str())
}

/// ADR 0036 §5: an embedding probe's answer is well-formed: this probe
/// version, 1..=[`EMBEDDING_PROBE_MAX_DIMENSION`] finite values whose
/// Euclidean norm is finite and above 1e-6.
fn embedding_evidence_ok(evidence: &pb::EmbeddingProbeEvidence) -> bool {
    let norm = evidence
        .vector
        .iter()
        .map(|value| f64::from(*value).powi(2))
        .sum::<f64>()
        .sqrt();
    evidence.probe_version == EMBEDDING_PROBE_VERSION
        && (1..=EMBEDDING_PROBE_MAX_DIMENSION).contains(&evidence.vector.len())
        && evidence.vector.iter().all(|value| value.is_finite())
        && norm.is_finite()
        && norm > 1e-6
}

/// ADR 0041 §4: bounded object evidence and a nonempty canonical declared set.
pub const EXTRACTION_PROBE_MAX_BYTES: usize =
    keystone_domain::completion::EXTRACTION_PROBE_MAX_BYTES;
pub const EXTRACTION_PROBE_VERSION: u32 = 1;

fn extraction_evidence_ok(evidence: &pb::ExtractionProbeEvidence) -> bool {
    use keystone_config::extractions::FieldType;
    let mut previous = None;
    evidence.probe_version == EXTRACTION_PROBE_VERSION
        && !evidence.declared_field_types.is_empty()
        && evidence.declared_field_types.iter().all(|name| {
            let Some(index) = FieldType::ALL
                .iter()
                .position(|candidate| candidate.name() == name)
            else {
                return false;
            };
            let ordered = previous.is_none_or(|last| last < index);
            previous = Some(index);
            ordered
        })
        && evidence.answers_json.len() <= EXTRACTION_PROBE_MAX_BYTES
        && serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(
            &evidence.answers_json,
        )
        .is_ok()
}

/// SPEC §13: shape and exact command binding only. The caller must establish the
/// authenticated host/session and observation freshness before consuming evidence.
pub fn validate_result(
    command: &MemberCommand,
    result: &pb::MemberExecutionResult,
) -> Result<(), GroupIdentityError> {
    if result.identity != command.to_wire().identity
        || !matches!(
            result.state.as_str(),
            "accepted" | "attempted" | "launched" | "completed" | "tombstone"
        )
        || result.processes.len() > 256
        || result.observed_at_unix_ms < 0
    {
        return Err(GroupIdentityError);
    }
    let mut seen = std::collections::BTreeSet::new();
    for process in &result.processes {
        if process.pid == 0
            || process.start_ticks == 0
            || process.role.is_empty()
            || process.role.len() > 128
            || process.boot_id.is_empty()
            || process.boot_id.len() > 128
            || !matches!(process.presence.as_str(), "alive" | "gone" | "unknown")
            || !seen.insert((process.pid, &process.boot_id, process.start_ticks))
        {
            return Err(GroupIdentityError);
        }
    }
    // ADR 0035 §6: a rank names a GPU of a launch's device list, each rank at
    // most once, and a `rank-N` role is the rank process of rank N. Results
    // of other commands name a launch's processes by role alone.
    let devices = command
        .action
        .launch_plan()
        .map_or(0, |plan| plan.devices.len());
    let mut ranks = std::collections::BTreeSet::new();
    for process in &result.processes {
        let Some(rank) = process.rank else {
            continue;
        };
        if usize::try_from(rank).map_or(true, |rank| rank >= devices)
            || !ranks.insert(rank)
            || keystone_domain::completion::rank_role(&process.role)
                .is_some_and(|named| named != rank)
        {
            return Err(GroupIdentityError);
        }
    }
    // ADR 0014 amendment A12: kernel builds belong to a usable launch only
    // (ADR 0028 §9: a group's head is one).
    if !result.kernel_builds.is_empty()
        && (command.action.launch_plan().is_none()
            || !result.model_usable
            || result.kernel_builds.len() > MAX_KERNEL_BUILDS
            || result
                .kernel_builds
                .iter()
                .any(|b| b.from_unix_ms < 0 || b.from_unix_ms > b.until_unix_ms))
    {
        return Err(GroupIdentityError);
    }
    // ADR 0037 §7: a LaunchSingle's engine tracing decision, one closed
    // state; nothing on any other result.
    if !result.engine_tracing.is_empty()
        && !(matches!(command.action, MemberAction::LaunchSingle(_))
            && ENGINE_TRACING_STATES.contains(&result.engine_tracing.as_str()))
    {
        return Err(GroupIdentityError);
    }
    // ADR 0028 §11: escalation is evidence of a completed Terminate only.
    if result.escalated
        && !(matches!(command.action, MemberAction::Terminate { .. })
            && result.state == "completed")
    {
        return Err(GroupIdentityError);
    }
    // ADR 0028 §9: generated token ids answer a completed completion probe
    // only, never more than it asked for.
    if !result.probe_tokens.is_empty() {
        let asked = match &command.action {
            MemberAction::Probe {
                max_tokens: Some(max_tokens),
                ..
            } if result.state == "completed" => *max_tokens as usize,
            _ => 0,
        };
        if result.probe_tokens.len() > asked {
            return Err(GroupIdentityError);
        }
    }
    // Owner decision 2026-10-09: generated text answers a completed
    // completion probe only, bounded.
    if !result.probe_text.is_empty()
        && !(matches!(
            command.action,
            MemberAction::Probe {
                max_tokens: Some(_),
                ..
            }
        ) && result.state == "completed"
            && result.probe_text.len() <= PROBE_TEXT_MAX_BYTES)
    {
        return Err(GroupIdentityError);
    }
    // ADR 0030 §4: a decision answer belongs to a completed decision probe
    // only, and must be well-formed.
    if let Some(evidence) = &result.probe_decision {
        if !(matches!(command.action, MemberAction::Probe { decision: true, .. })
            && result.state == "completed"
            && decision_evidence_ok(evidence))
        {
            return Err(GroupIdentityError);
        }
    }
    // ADR 0036 §§5, 6: an embedding answer belongs to a completed embedding
    // probe only, and must be well-formed.
    if let Some(evidence) = &result.probe_embedding {
        if !(matches!(
            command.action,
            MemberAction::Probe {
                embedding: true,
                ..
            }
        ) && result.state == "completed"
            && embedding_evidence_ok(evidence))
        {
            return Err(GroupIdentityError);
        }
    }
    // SPEC §6.1; ADR 0041 §§4–5: the first startup answer is the wake
    // reference; subsequent answers belong to completed extraction probes.
    // Absence remains valid for journals retained by older hosts.
    if let Some(evidence) = &result.probe_extraction {
        let action_ok = match &command.action {
            MemberAction::Probe {
                extraction: true, ..
            } => result.state == "completed",
            MemberAction::LaunchSingle(plan) => {
                result.state == "launched"
                    && result.model_usable
                    && result.claim_retained
                    && result.launch_failure.is_empty()
                    && result.refused.is_empty()
                    && serde_json::from_str::<serde_json::Value>(&plan.deployment_config)
                        .ok()
                        .is_some_and(|config| config["api"] == "extractions")
            }
            _ => false,
        };
        if !(action_ok && extraction_evidence_ok(evidence)) {
            return Err(GroupIdentityError);
        }
    }
    // SPEC §10: `cache_salt_supported` belongs only to a usable, claim-retaining
    // LaunchSingle; any other result claiming it is malformed.
    if result.cache_salt_supported
        && !(matches!(command.action, MemberAction::LaunchSingle(_))
            && result.state == "launched"
            && result.model_usable
            && result.claim_retained
            && result.launch_failure.is_empty()
            && result.refused.is_empty())
    {
        return Err(GroupIdentityError);
    }
    // A probe, park, restore or abort reports on exactly the launch it names,
    // whatever the outcome.
    if let MemberAction::Probe { owned_handle, .. }
    | MemberAction::Park { owned_handle }
    | MemberAction::Restore { owned_handle, .. }
    | MemberAction::AbortRequest { owned_handle, .. } = &command.action
    {
        if result.owned_handle != *owned_handle {
            return Err(GroupIdentityError);
        }
    }
    // ADR 0032 §3: an abort answers `completed` (posted and answered, or
    // refused with nothing posted) or `attempted` (posted, no answer), and
    // carries nothing but its launch's handle: no claim, process, binding or
    // evidence. Only a completed one may carry a refusal.
    if matches!(command.action, MemberAction::AbortRequest { .. })
        && (!matches!(result.state.as_str(), "completed" | "attempted")
            || result.claim_retained
            || result.model_usable
            || !result.processes.is_empty()
            || !result.binding_id.is_empty()
            || !result.incarnation.is_empty()
            || !result.launch_failure.is_empty()
            || result.residency.is_some())
    {
        return Err(GroupIdentityError);
    }
    // Residency evidence belongs to Park and Restore results only.
    let residency = match (&command.action, &result.residency) {
        (MemberAction::Park { .. } | MemberAction::Restore { .. }, residency) => residency.as_ref(),
        (_, None) => None,
        (_, Some(_)) => return Err(GroupIdentityError),
    };
    let claim = match residency {
        Some(evidence) => validate_residency(&command.action, evidence)?,
        None => ResidencyClaim::None,
    };
    // ADR 0014 §7 (WE3): checkpoint evidence belongs to DigestCheckpoint
    // results only, and a DigestCheckpoint result is nothing but that evidence.
    match (&command.action, &result.checkpoint) {
        (MemberAction::DigestCheckpoint(plan), Some(evidence)) => {
            validate_checkpoint(plan, evidence)?;
            if result.state != "completed"
                || result.claim_retained
                || result.model_usable
                || !result.processes.is_empty()
                || !result.owned_handle.is_empty()
                || !result.binding_id.is_empty()
                || !result.incarnation.is_empty()
            {
                return Err(GroupIdentityError);
            }
        }
        (MemberAction::DigestCheckpoint(_), None) => return Err(GroupIdentityError),
        (_, Some(_)) => return Err(GroupIdentityError),
        (_, None) => {}
    }
    // ADR 0008: source evidence belongs to MaterializeSource results only, and
    // such a result is nothing but that evidence.
    match (&command.action, &result.source) {
        (MemberAction::MaterializeSource(plan), Some(evidence)) => {
            validate_source(plan, evidence)?;
            if result.state != "completed"
                || result.claim_retained
                || result.model_usable
                || !result.processes.is_empty()
                || !result.owned_handle.is_empty()
                || !result.binding_id.is_empty()
                || !result.incarnation.is_empty()
                || result.checkpoint.is_some()
                || result.residency.is_some()
            {
                return Err(GroupIdentityError);
            }
        }
        (MemberAction::MaterializeSource(_), None) => return Err(GroupIdentityError),
        (_, Some(_)) => return Err(GroupIdentityError),
        (_, None) => {}
    }
    // SPEC §13.3: tail evidence belongs to EngineLogTail results only, and
    // such a result is nothing but that evidence.
    match (&command.action, &result.engine_log) {
        (MemberAction::EngineLogTail(plan), Some(evidence)) => {
            validate_engine_log(plan, evidence)?;
            if result.state != "completed"
                || result.claim_retained
                || result.model_usable
                || !result.processes.is_empty()
                || !result.owned_handle.is_empty()
                || !result.binding_id.is_empty()
                || !result.incarnation.is_empty()
                || result.checkpoint.is_some()
                || result.residency.is_some()
                || result.source.is_some()
            {
                return Err(GroupIdentityError);
            }
        }
        (MemberAction::EngineLogTail(_), None) => return Err(GroupIdentityError),
        (_, Some(_)) => return Err(GroupIdentityError),
        (_, None) => {}
    }
    validate_prepare(command, result)?;
    validate_refusal(command, result)?;
    validate_launch_failure(command, result)?;
    validate_lmcache(command, result)?;
    let named_binding = !result.binding_id.is_empty()
        && result.binding_id.len() <= 128
        && !result.incarnation.is_empty()
        && result.incarnation.len() <= 128;
    // ADR 0033 §7: a `restart_only` park stopped the engine and kept the
    // launch's LMCache server: only the server's group is alive.
    let engine_stopped = result
        .residency
        .as_ref()
        .is_some_and(|evidence| evidence.engine_stopped);
    // SPEC §§9.1, 10: parked or restored is claimed only on completion, by the
    // still-owned launch it names, whose api and worker processes are alive.
    // Process identity unchanged against the retained launch is the caller's
    // comparison; this checks that the evidence names one coherent live group.
    if claim != ResidencyClaim::None
        && (result.state != "completed"
            || !result.claim_retained
            || !named_binding
            || !if engine_stopped {
                live_server_alone(result)
            } else {
                live_group(result, false)
            })
    {
        return Err(GroupIdentityError);
    }
    if result.model_usable {
        // SPEC §6.1: only the native readiness evidence of the launch itself, or of
        // a fresh probe of the retained launch (including the probe that closes
        // a restore), can claim a usable model. A park never can.
        let bound = match &command.action {
            MemberAction::LaunchSingle(plan) => {
                result.state == "launched"
                    && result.binding_id == plan.binding_id
                    && result.incarnation == plan.incarnation
                    && result.owned_handle == command.identity.command_id
            }
            // ADR 0028 §9: only the head serves; its readiness is the group's.
            // A worker (no service port) never claims a usable model.
            MemberAction::Launch { member, .. } => {
                member.service_port != 0
                    && result.state == "launched"
                    && result.binding_id == member.binding_id
                    && result.incarnation == member.incarnation
                    && result.owned_handle == command.identity.command_id
            }
            MemberAction::Probe { .. } => result.state == "completed" && named_binding,
            MemberAction::Restore { .. } => {
                result.state == "completed" && named_binding && claim == ResidencyClaim::Restored
            }
            _ => false,
        };
        if !bound || !result.claim_retained || !live_group(result, true) {
            return Err(GroupIdentityError);
        }
    }
    Ok(())
}

/// The alive processes of a result, as identities.
fn alive(result: &pb::MemberExecutionResult) -> Vec<keystone_domain::completion::ProcessIdentity> {
    result
        .processes
        .iter()
        .filter(|p| p.presence == "alive")
        .map(|p| keystone_domain::completion::ProcessIdentity {
            role: p.role.clone(),
            pid: p.pid,
            boot_id: p.boot_id.clone(),
            start_ticks: p.start_ticks,
        })
        .collect()
}

/// The alive processes of a result form one local group with an api process and
/// at least one worker, all on one boot with distinct roles and PIDs. ADR 0023 §6:
/// for a readiness claim (`single`), a group of one process is its api process
/// alone, as TensorFold serves from one; a residency claim keeps its worker, as
/// only the engines with workers park. ADR 0033 §3: the launch's LMCache server
/// group, when it has one, is on the same boot and does not count as the
/// engine's.
fn live_group(result: &pb::MemberExecutionResult, single: bool) -> bool {
    let current = alive(result);
    let single = single
        && result
            .processes
            .iter()
            .filter(|p| !is_lmcache_role(&p.role))
            .count()
            == 1;
    current.iter().any(|p| p.role == "api")
        && (single || current.iter().any(|p| p.role.starts_with("worker-")))
        && keystone_domain::group::validate_local_processes(&current).is_ok()
}

/// ADR 0033 §7: the alive processes of a restart-parked launch are its LMCache
/// server's group alone: the `lmcache` leader, no engine process, one boot.
fn live_server_alone(result: &pb::MemberExecutionResult) -> bool {
    let current = alive(result);
    current.iter().any(|p| p.role == LMCACHE_ROLE)
        && current.iter().all(|p| p.is_lmcache())
        && keystone_domain::group::validate_local_processes(&current).is_ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResidencyClaim {
    None,
    Parked,
    Restored,
}

/// The closed refusal categories a host may report for a checkpoint.
pub const CHECKPOINT_REFUSALS: &[&str] = &[
    "invalid_root",
    "unsafe_file",
    "too_large",
    "changed",
    "io_error",
    "unauthorized",
    "not_materializable",
];

/// SPEC §13: the closed categories a host reports when its own policy refused
/// a launch, park or restore before any effect. `checkpoint_mismatch`: the
/// checkpoint no longer measures to the recorded digest (ADR 0014 §7);
/// `checkpoint_unverified`: it could not be measured; `insufficient_memory`:
/// the host's pool cannot hold the allocation now; `residency_tier`: the
/// launch's declared tier does not park (ADR 0012); `runtime_integrity`: a
/// module the engine imports from keystone's runtime directory is missing, not a
/// regular file, not the agent user's, writable by other, or writable by a
/// group other than the agent user's private group (SPEC §9.1, §13.3);
/// `device_conflict`: the launch's device claim conflicts with a launch the
/// host still claims (an exclusive claim on a shared device, SPEC §7.3);
/// `port_conflict`: the leased port belongs to a launch the host still claims
/// (per-launch claims, SPEC §3.1), or another program listens on it; `unauthorized`: any other local policy
/// refusal. `insufficient_memory` also covers the host's managed or host-KV
/// budget with every claimed launch counted. ADR 0008 (owner decision
/// 2026-09-23): `installation_drift`: the installation no longer measures to
/// its registered fingerprint and its host policy says `refuse`;
/// `capability_missing:deep_park`: a launch declared `deep`, or a Park, needs
/// internals the installation's launch-time probe found missing (declare
/// `restart_only` instead); `capability_missing:core`: the installation lacks
/// an interface every launch needs. Discrete GPU design §4:
/// `insufficient_device_memory`: a GPU's own memory domain cannot hold the
/// launch's allocation there with its free reserve kept, now or beside every
/// claimed launch. ADR 0029 §6: `engine_config_file`: a llama.cpp launch on a
/// host where `/etc/llama.cpp/config.ini` exists (llama-server would fill
/// every option the command leaves unset from it).
/// ADR 0017 / #235: `installation_unsupported:editable` is sent only toward
/// a server whose SessionReady advertises `installation_unsupported`.
/// SPEC §13.3 / T67: `source_incomplete:config`, `source_incomplete:tokenizer`,
/// `source_incomplete:draft_config`: a vLLM or SGLang launch whose local model
/// directory (or draft model directory) lacks a file the engine cannot start
/// offline without; sent only toward a server advertising `source_incomplete`.
pub const POLICY_REFUSALS: &[&str] = &[
    "checkpoint_mismatch",
    "checkpoint_unverified",
    "insufficient_memory",
    "insufficient_device_memory",
    // ADR 0014 A25 / T52: unified engine profiling sees a larger physical
    // pool than the cgroup-aware capacity its fixed share charged.
    "fixed_share_total_exceeds_ceiling",
    // SPEC §§7.2, 8.2 / ADR 0014 A25 / T52: the current physical pool
    // differs from the immutable unified share's frozen basis.
    "fixed_share_memory_total_changed",
    "residency_tier",
    "runtime_integrity",
    "unauthorized",
    "device_conflict",
    "port_conflict",
    "installation_drift",
    "capability_missing:deep_park",
    "capability_missing:core",
    "engine_config_file",
    "installation_unsupported:editable",
    keystone_config::local_source::MISSING_CONFIG,
    keystone_config::local_source::MISSING_TOKENIZER,
    keystone_config::local_source::MISSING_DRAFT_CONFIG,
    // T68: older hosts can still return the saved-profile refusal.
    keystone_config::registration::RETIRED_ENGINE_CODE,
];

/// Whether `reason` is one of the closed [`POLICY_REFUSALS`].
pub fn is_policy_refusal(reason: &str) -> bool {
    POLICY_REFUSALS.contains(&reason)
}

/// ADR 0033 §§9, 14: whether `reason` is the code a `lmcache: required`
/// launch is refused with when its host finds LMCache unusable before any
/// effect (its launch-time check, or its own settings): the
/// `required_refusal` of any reason but the deployment's own `disabled` and
/// the three found only once something ran (`server_start_failed`,
/// `listener_exposed`, `engine_start_failed`, which fail the launch instead).
pub fn is_lmcache_refusal(reason: &str) -> bool {
    use keystone_config::lmcache::LmcacheOffReason as R;
    R::ALL.into_iter().any(|off| {
        !matches!(
            off,
            R::Disabled | R::ServerStartFailed | R::ListenerExposed | R::EngineStartFailed
        ) && off.required_refusal() == reason
    })
}

/// ADR 0028 §7, §16: the closed codes a host refuses a group Prepare (and a
/// group Launch's re-run of its checks) with. The port codes name one nonzero
/// port. `group_topology_invalid`: the plan gives a member more than one rank
/// (ADR 0028 §2: one rank per member in this version).
pub const PREPARE_REFUSALS: &[&str] = &[
    "group_topology_invalid",
    "group_profile_mismatch",
    "group_checkpoint_mismatch",
    "peer_address_not_local",
    "host_tuning_missing:memlock",
    "host_tuning_missing:infiniband",
];

/// Whether `reason` is a closed Prepare refusal: one of [`PREPARE_REFUSALS`],
/// or `rendezvous_port_in_use:<port>` / `service_port_in_use:<port>`.
pub fn is_prepare_refusal(reason: &str) -> bool {
    PREPARE_REFUSALS.contains(&reason)
        || ["rendezvous_port_in_use:", "service_port_in_use:"]
            .iter()
            .filter_map(|prefix| reason.strip_prefix(prefix))
            .any(|port| {
                port.bytes().all(|b| b.is_ascii_digit())
                    && port.parse::<u16>().is_ok_and(|port| port != 0)
            })
}

/// ADR 0032 §3: the closed codes a host refuses an AbortRequest with, having
/// posted nothing. `launch_not_retained`: the command does not name a launch
/// this host retains for its deployment, member, profile and generation (a
/// handle it never launched or no longer claims, a forged deployment, another
/// generation), or that launch is not serving (parked, or its engine is no
/// longer the group that proved it ready), or its credentials are gone.
/// `request_abort_unsupported`: the retained launch's engine lacks the
/// capability (SGLang 0.5.22 with one tokenizer worker, ADR 0017), or the
/// document it was approved under no longer resolves to show it has it.
/// `deadline_passed`: the command's deadline had passed on the host's clock
/// when it arrived; an abort is too short-lived to end a session over clock
/// skew, so it is answered instead.
pub const ABORT_REFUSALS: &[&str] = &[
    "launch_not_retained",
    "request_abort_unsupported",
    "deadline_passed",
];

/// SPEC §13: a policy refusal is terminal evidence that nothing happened. A
/// refused launch completed with no claim, no process and no usable model; a
/// refused Park or Restore left the launch `unchanged`. ADR 0028 §7: a refused
/// Prepare carries one closed group code (its effect-free shape is checked for
/// every Prepare result by [`validate_prepare`]). ADR 0028 §8 (R7): a group
/// Launch whose host checks fail again at launch is refused like a single
/// launch, with either a closed group code or a closed policy category, and
/// names no binding. ADR 0032 §3: a refused AbortRequest carries one closed
/// abort code ([`ABORT_REFUSALS`]) and names only its launch's handle. No
/// other action carries a refusal.
fn validate_refusal(
    command: &MemberCommand,
    result: &pb::MemberExecutionResult,
) -> Result<(), GroupIdentityError> {
    if result.refused.is_empty() {
        return Ok(());
    }
    let unchanged = result
        .residency
        .as_ref()
        .is_some_and(|r| r.state == "unchanged");
    let (shape, closed) = match &command.action {
        MemberAction::LaunchSingle(_) => (
            !result.claim_retained
                && result.processes.is_empty()
                && result.owned_handle == command.identity.command_id,
            // ADR 0033 §9: or a `lmcache: required` launch's host-found code.
            is_policy_refusal(&result.refused) || is_lmcache_refusal(&result.refused),
        ),
        MemberAction::Park { .. } | MemberAction::Restore { .. } => {
            (unchanged, is_policy_refusal(&result.refused))
        }
        // ADR 0032 §3: nothing was posted to the engine.
        MemberAction::AbortRequest { owned_handle, .. } => (
            !result.claim_retained
                && result.processes.is_empty()
                && result.owned_handle == *owned_handle,
            ABORT_REFUSALS.contains(&result.refused.as_str()),
        ),
        MemberAction::Prepare(_) => (true, is_prepare_refusal(&result.refused)),
        MemberAction::Launch { .. } => (
            !result.claim_retained
                && result.processes.is_empty()
                && result.owned_handle == command.identity.command_id
                && result.binding_id.is_empty()
                && result.incarnation.is_empty(),
            is_prepare_refusal(&result.refused) || is_policy_refusal(&result.refused),
        ),
        _ => (false, false),
    };
    if !shape || !closed || result.state != "completed" || result.model_usable {
        return Err(GroupIdentityError);
    }
    Ok(())
}

/// ADR 0028 §7: a Prepare has no process effect. Every Prepare result, passed
/// or refused, is completed and claims nothing: no claim, no process, no owned
/// handle, binding or incarnation.
fn validate_prepare(
    command: &MemberCommand,
    result: &pb::MemberExecutionResult,
) -> Result<(), GroupIdentityError> {
    if matches!(command.action, MemberAction::Prepare(_))
        && (result.state != "completed"
            || result.claim_retained
            || !result.processes.is_empty()
            || !result.owned_handle.is_empty()
            || !result.binding_id.is_empty()
            || !result.incarnation.is_empty())
    {
        return Err(GroupIdentityError);
    }
    Ok(())
}

/// The longest launch failure a host may report.
pub const MAX_LAUNCH_FAILURE_BYTES: usize = 256;

/// SPEC §§6.4, 13.2: a launch failure is one printable line of at most
/// [`MAX_LAUNCH_FAILURE_BYTES`], carried only by a LaunchSingle that launched,
/// is not usable, and whose recorded processes are all gone.
pub fn is_launch_failure_text(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_LAUNCH_FAILURE_BYTES
        && text.bytes().all(|b| (0x20..0x7f).contains(&b))
}

fn validate_launch_failure(
    command: &MemberCommand,
    result: &pb::MemberExecutionResult,
) -> Result<(), GroupIdentityError> {
    if result.launch_failure.is_empty() {
        return Ok(());
    }
    let exited = command.action.launch_plan().is_some()
        && result.state == "launched"
        && !result.model_usable
        && !result.processes.is_empty()
        && result.processes.iter().all(|p| p.presence == "gone");
    if !exited || !is_launch_failure_text(&result.launch_failure) {
        return Err(GroupIdentityError);
    }
    Ok(())
}

/// ADR 0033 §§8, 9: the longest detail a launch's LMCache report carries.
pub const MAX_LMCACHE_DETAIL_BYTES: usize = 2048;

/// ADR 0033 §§3, 8, 9: whether a launch ran with LMCache.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchLmcacheState {
    On,
    Off,
}

/// ADR 0033 §§3, 8, 9 (lifecycle design §10): what became of one launch's
/// LMCache, reported with its LaunchSingle and Restore results. `On` names
/// the server's ports and pool; `Off` a closed reason and its detail (the
/// redacted engine log tail for `engine_start_failed`, else the reason's
/// sentence), and whether the engine failed with the connector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchLmcache {
    pub state: LaunchLmcacheState,
    pub reason: Option<keystone_config::lmcache::LmcacheOffReason>,
    pub detail: String,
    pub rpc_port: u16,
    pub http_port: u16,
    pub pool_bytes: i64,
    pub connector_failed: bool,
}

impl LaunchLmcache {
    /// LMCache ran: the server on these ports with this pool.
    pub fn on(rpc_port: u16, http_port: u16, pool_bytes: i64) -> Self {
        Self {
            state: LaunchLmcacheState::On,
            reason: None,
            detail: String::new(),
            rpc_port,
            http_port,
            pool_bytes,
            connector_failed: false,
        }
    }

    /// LMCache was off for `reason`. The detail keeps its last
    /// [`MAX_LMCACHE_DETAIL_BYTES`] (a log tail's newest lines) with every
    /// control character but a newline or tab replaced by a space.
    pub fn off(
        reason: keystone_config::lmcache::LmcacheOffReason,
        detail: &str,
        connector_failed: bool,
    ) -> Self {
        let mut start = detail.len().saturating_sub(MAX_LMCACHE_DETAIL_BYTES);
        while !detail.is_char_boundary(start) {
            start += 1;
        }
        Self {
            state: LaunchLmcacheState::Off,
            reason: Some(reason),
            detail: detail[start..]
                .chars()
                .map(|c| {
                    if c.is_control() && c != '\n' && c != '\t' {
                        ' '
                    } else {
                        c
                    }
                })
                .collect(),
            rpc_port: 0,
            http_port: 0,
            pool_bytes: 0,
            connector_failed: connector_failed
                && reason == keystone_config::lmcache::LmcacheOffReason::EngineStartFailed,
        }
    }

    pub fn to_wire(&self) -> pb::LaunchLmcacheReport {
        pb::LaunchLmcacheReport {
            state: match self.state {
                LaunchLmcacheState::On => "on",
                LaunchLmcacheState::Off => "off",
            }
            .into(),
            reason: self.reason.map(|r| r.code().to_owned()).unwrap_or_default(),
            detail: self.detail.clone(),
            rpc_port: self.rpc_port.into(),
            http_port: self.http_port.into(),
            pool_bytes: self.pool_bytes,
            connector_failed: self.connector_failed,
        }
    }
}

impl TryFrom<&pb::LaunchLmcacheReport> for LaunchLmcache {
    type Error = GroupIdentityError;
    /// `on`: two distinct nonzero ports, a whole-GiB pool, nothing else.
    /// `off`: a closed reason, a detail of at most
    /// [`MAX_LMCACHE_DETAIL_BYTES`] without control characters but newline
    /// and tab, no port or pool, and `connector_failed` only beside
    /// `engine_start_failed`.
    fn try_from(report: &pb::LaunchLmcacheReport) -> Result<Self, Self::Error> {
        use keystone_config::lmcache::{LmcacheOffReason, GIB};
        match report.state.as_str() {
            "on" => {
                let port = |port: u32| u16::try_from(port).ok().filter(|port| *port != 0);
                let (Some(rpc_port), Some(http_port)) =
                    (port(report.rpc_port), port(report.http_port))
                else {
                    return Err(GroupIdentityError);
                };
                if rpc_port == http_port
                    || report.pool_bytes < GIB as i64
                    || report.pool_bytes % GIB as i64 != 0
                    || !report.reason.is_empty()
                    || !report.detail.is_empty()
                    || report.connector_failed
                {
                    return Err(GroupIdentityError);
                }
                Ok(Self::on(rpc_port, http_port, report.pool_bytes))
            }
            "off" => {
                let reason = LmcacheOffReason::parse(&report.reason).ok_or(GroupIdentityError)?;
                if report.detail.len() > MAX_LMCACHE_DETAIL_BYTES
                    || report
                        .detail
                        .chars()
                        .any(|c| c.is_control() && c != '\n' && c != '\t')
                    || report.rpc_port != 0
                    || report.http_port != 0
                    || report.pool_bytes != 0
                    || (report.connector_failed && reason != LmcacheOffReason::EngineStartFailed)
                {
                    return Err(GroupIdentityError);
                }
                Ok(Self {
                    state: LaunchLmcacheState::Off,
                    reason: Some(reason),
                    detail: report.detail.clone(),
                    rpc_port: 0,
                    http_port: 0,
                    pool_bytes: 0,
                    connector_failed: report.connector_failed,
                })
            }
            _ => Err(GroupIdentityError),
        }
    }
}

/// ADR 0033 §§8, 9: a launch's LMCache report belongs to a LaunchSingle or a
/// Restore result only, and is well formed.
fn validate_lmcache(
    command: &MemberCommand,
    result: &pb::MemberExecutionResult,
) -> Result<(), GroupIdentityError> {
    let Some(report) = &result.lmcache else {
        return Ok(());
    };
    if !matches!(
        command.action,
        MemberAction::LaunchSingle(_) | MemberAction::Restore { .. }
    ) {
        return Err(GroupIdentityError);
    }
    LaunchLmcache::try_from(report).map(|_| ())
}

/// ADR 0014 §7: `computed` carries a canonical digest and its weights;
/// `mismatch` additionally differs from a stated expectation; `refused` carries
/// only a closed reason; `sized` (a size-only request) carries the weights and
/// no digest. File counts and bytes are bounded by the host's walk. Only a
/// measurement names its provenance (amendment of 2026-10-08), from the closed
/// set; one that hashed every file is `measured` (or unnamed, an older host).
fn validate_checkpoint(
    plan: &DigestCheckpointPlan,
    evidence: &pb::CheckpointDigestEvidence,
) -> Result<(), GroupIdentityError> {
    use keystone_config::effective::DigestProvenance;
    let provenance = DigestProvenance::parse(&evidence.provenance);
    // ADR 0033 amendment A12: a model type, when named, is a table key as the
    // qualified parking table compares it.
    let model_type = evidence.model_type.is_empty()
        || keystone_config::lmcache::table_key(&evidence.model_type)
            == Some(evidence.model_type.as_str());
    // ADR 0034 §4: B and C come together: both known (positive, within the
    // store's integers) or both unknown (zero, and from an older host).
    let pool_basis = pool_basis_from_wire(evidence).is_some()
        || (evidence.kv_bytes_per_token == 0 && evidence.pool_context_tokens == 0);
    let measured = keystone_config::effective::is_checkpoint_digest(&evidence.digest)
        && evidence.weights_bytes >= 0
        && i64::try_from(evidence.excluded_weight_bytes)
            .ok()
            .and_then(|e| evidence.weights_bytes.checked_add(e))
            .is_some()
        && u64::try_from(evidence.weights_bytes)
            .ok()
            .and_then(|w| w.checked_add(evidence.excluded_weight_bytes))
            .is_some_and(|w| w <= evidence.total_bytes)
        && evidence.file_count <= 65_536
        && evidence.reason.is_empty()
        && model_type
        && pool_basis
        && evidence.state_slot_bytes.is_none_or(|bytes| bytes > 0)
        // ADR 0028 §5: a layout splits no more than the weights measured.
        && evidence.layout.as_ref().is_none_or(|layout| {
            layout_from_wire(layout).is_some_and(|l| l.sharded_bytes <= evidence.weights_bytes)
        })
        && match provenance {
            Some(DigestProvenance::Measured) => true,
            Some(DigestProvenance::Fetched | DigestProvenance::DeclaredTrusted) => {
                !evidence.full_rehash
            }
            None => false,
        }
        // ADR 0014 amendment A20: tables no larger than the weights measured.
        && evidence.tables.as_ref().is_none_or(|tables| {
            tables_from_wire(tables).is_some_and(|t| t.bytes <= evidence.weights_bytes)
        })
        // ADR 0029 §9: GGUF facts in range (a draft model outside the
        // checkpoint may make them larger than its weights).
        && evidence
            .gguf
            .as_ref()
            .is_none_or(|gguf| gguf_from_wire(gguf).is_some());
    let ok = match evidence.state.as_str() {
        // A size-only request is answered `sized` (or refused), never hashed.
        "computed" | "mismatch" if plan.size_only => false,
        "sized" => {
            plan.size_only
                && evidence.digest.is_empty()
                && evidence.weights_bytes >= 0
                && i64::try_from(evidence.excluded_weight_bytes)
                    .ok()
                    .and_then(|e| evidence.weights_bytes.checked_add(e))
                    .is_some()
                && u64::try_from(evidence.weights_bytes)
                    .ok()
                    .and_then(|w| w.checked_add(evidence.excluded_weight_bytes))
                    .is_some_and(|w| w <= evidence.total_bytes)
                && evidence.file_count <= 65_536
                && evidence.reason.is_empty()
                && model_type
                && pool_basis
                && !evidence.full_rehash
                && evidence.state_slot_bytes.is_none()
                && evidence.layout.is_none()
                && evidence.provenance.is_empty()
                && evidence.tables.is_none()
                && evidence.gguf.is_none()
        }
        "computed" => {
            measured
                && plan
                    .expected_digest
                    .as_ref()
                    .is_none_or(|expected| *expected == evidence.digest)
        }
        "mismatch" => {
            measured
                && plan
                    .expected_digest
                    .as_ref()
                    .is_some_and(|expected| *expected != evidence.digest)
        }
        "refused" => {
            evidence.digest.is_empty()
                && evidence.weights_bytes == 0
                && evidence.file_count == 0
                && evidence.total_bytes == 0
                && !evidence.full_rehash
                && evidence.state_slot_bytes.is_none()
                && evidence.layout.is_none()
                && evidence.provenance.is_empty()
                && evidence.tables.is_none()
                && evidence.gguf.is_none()
                && evidence.model_type.is_empty()
                && evidence.kv_bytes_per_token == 0
                && evidence.pool_context_tokens == 0
                && evidence.excluded_weight_bytes == 0
                && CHECKPOINT_REFUSALS.contains(&evidence.reason.as_str())
        }
        _ => false,
    };
    if !ok {
        return Err(GroupIdentityError);
    }
    Ok(())
}

/// ADR 0008: `verified` carries its bytes; `downloading` its progress (a
/// total of zero until sized); `failed` only a closed reason; `pending`
/// nothing. The key must be the one the plan's source names.
fn validate_source(
    plan: &MaterializeSourcePlan,
    evidence: &pb::ModelSourceEvidence,
) -> Result<(), GroupIdentityError> {
    let quiet =
        evidence.reason.is_empty() && evidence.detail.is_empty() && !evidence.reservation_retained;
    let ok = evidence.source_key == plan.source_key
        && match evidence.state.as_str() {
            "pending" => quiet && evidence.bytes_done == 0 && evidence.bytes_total == 0,
            "downloading" => {
                quiet
                    && (evidence.bytes_total == 0 && evidence.bytes_done == 0
                        || evidence.bytes_done <= evidence.bytes_total)
            }
            "verified" => quiet && evidence.bytes_done == evidence.bytes_total,
            "failed" => {
                evidence.bytes_done == 0
                    && evidence.bytes_total == 0
                    && keystone_config::model_source::reason::ALL
                        .contains(&evidence.reason.as_str())
                    && keystone_config::model_source::valid_failure_detail(&evidence.detail)
            }
            _ => false,
        };
    if !ok {
        return Err(GroupIdentityError);
    }
    Ok(())
}

/// SPEC §13.3: `served` carries at most the plan's bytes of text; `missing`,
/// `raw` and `unreadable` carry nothing.
fn validate_engine_log(
    plan: &EngineLogTailPlan,
    evidence: &pb::EngineLogTailEvidence,
) -> Result<(), GroupIdentityError> {
    let ok = match evidence.state.as_str() {
        "served" => evidence.text.len() <= plan.max_bytes as usize,
        "missing" | "raw" | "unreadable" => evidence.text.is_empty() && !evidence.truncated,
        _ => false,
    };
    if !ok {
        return Err(GroupIdentityError);
    }
    Ok(())
}

/// Bounds on residency evidence. At most this many milestones, each a short
/// engine-generic step name (SPEC §17: never unbounded or user-derived labels).
pub const MAX_RESIDENCY_MILESTONES: usize = 32;
pub const MAX_MILESTONE_LEN: usize = 64;

fn validate_residency(
    action: &MemberAction,
    evidence: &pb::ResidencyEvidence,
) -> Result<ResidencyClaim, GroupIdentityError> {
    let claim = match (action, evidence.state.as_str()) {
        (MemberAction::Park { .. }, "parked") => ResidencyClaim::Parked,
        (MemberAction::Restore { .. }, "restored") => ResidencyClaim::Restored,
        (_, "unchanged" | "unknown") => ResidencyClaim::None,
        // A park can never claim restored, nor a restore parked.
        _ => return Err(GroupIdentityError),
    };
    if evidence.mem_available_before_bytes < -1
        || evidence.mem_available_after_bytes < -1
        || evidence.milestones.len() > MAX_RESIDENCY_MILESTONES
        || evidence.milestones.iter().any(|m| {
            m.is_empty()
                || m.len() > MAX_MILESTONE_LEN
                || !m
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.-".contains(&b))
        })
        // ADR 0033 §7: only a completed restart-park says its engine stopped.
        || (evidence.engine_stopped && claim != ResidencyClaim::Parked)
    {
        return Err(GroupIdentityError);
    }
    Ok(claim)
}
