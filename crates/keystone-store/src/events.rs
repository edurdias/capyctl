use rusqlite::{params, Transaction, TransactionBehavior};
use serde::Serialize;

const MAX_EVENTS: i64 = 100_000;
const MAX_BYTES: i64 = 64 * 1024 * 1024;
const MAX_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const MAX_PAYLOAD: usize = 16 * 1024;
pub const MAX_REPLAY_PAGE_SIZE: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventCursor {
    pub incarnation: String,
    pub sequence: i64,
}
impl std::fmt::Display for EventCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.incarnation, self.sequence)
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagementEvent {
    pub cursor: EventCursor,
    pub recorded_at_ms: i64,
    pub kind: String,
    pub deployment_id: Option<String>,
    pub operation_id: Option<String>,
    pub payload_json: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventPage {
    pub events: Vec<ManagementEvent>,
    pub high_water: EventCursor,
}

#[derive(Debug, thiserror::Error)]
pub enum EventReadError {
    #[error("malformed event cursor")]
    MalformedCursor,
    #[error("event cursor belongs to another database incarnation")]
    WrongIncarnation,
    #[error("event cursor is ahead of the database")]
    FutureCursor,
    #[error("event cursor has expired")]
    ExpiredCursor,
    #[error("invalid event page limit")]
    InvalidLimit,
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
}
#[derive(Debug, thiserror::Error)]
pub(crate) enum EventWriteError {
    #[error("invalid event transition metadata")]
    InvalidMetadata,
    #[error("event payload exceeds 16 KiB")]
    PayloadTooLarge,
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Serialization(#[from] serde_json::Error),
}
/// SPEC §16.5 / ADR 0025 §1: a revised ceiling records the capacity observed
/// when it was resolved, alongside the old and new limits. Older policies did
/// not retain their observed capacity; never infer it from rounded limits.
#[derive(Serialize)]
pub(crate) struct PolicyMemoryChange {
    pub domain: String,
    pub observed_capacity_bytes: i64,
    pub previous_managed_limit_bytes: i64,
    pub previous_free_reserve_bytes: i64,
    pub managed_limit_bytes: i64,
    pub free_reserve_bytes: i64,
}

/// SPEC §8.2 / ADR 0014 A25: a new revision records its changed denominator.
#[derive(Serialize)]
pub(crate) struct MemoryShareTotalChange {
    pub previous_total_bytes: i64,
    pub total_bytes: i64,
}

#[derive(Serialize)]
#[serde(tag = "version")]
pub(crate) enum EventMetadata {
    /// ADR 0046 / T61: the actor link commits with the command receipt,
    /// including when it joins an existing operation.
    #[serde(rename = "1")]
    OperationCommandAccepted {
        principal_id: String,
        operation_id: EventOperationId,
        deployment_id: EventOperationId,
    },
    /// ADR 0046 / T61: administrators see attribution; desktop streams strip it.
    #[serde(rename = "1")]
    DesktopActionRecorded {
        grant_id: String,
        grant_name: String,
        deployment_id: String,
        instance_index: Option<u32>,
        action: String,
        idempotency_key: String,
        outcome: String,
        operation_id: Option<String>,
    },
    #[serde(rename = "1")]
    InferenceKeyChanged {
        key_id: String,
        name: String,
        action: crate::inference_keys::Action,
        #[serde(flatten)]
        actor: crate::inference_keys::Actor,
    },
    #[serde(rename = "1")]
    UnarmedStopRecorded {
        transition: UnarmedStopTransition,
        operation_id: EventOperationId,
        deployment_id: EventOperationId,
        step_id: EventOperationId,
        session_epoch: i64,
        committed_epoch: Option<u64>,
    },
    #[serde(rename = "1")]
    OrdinaryCleanupRecorded {
        transition: OrdinaryCleanupTransition,
        operation_id: EventOperationId,
        deployment_id: EventOperationId,
        step_id: EventOperationId,
        session_epoch: i64,
        committed_epoch: Option<u64>,
    },
    #[serde(rename = "1")]
    LifecycleRecorded {
        transition: LifecycleTransition,
        operation_id: EventOperationId,
        deployment_id: EventOperationId,
        step_id: EventOperationId,
        session_epoch: i64,
        committed_epoch: Option<u64>,
    },
    #[serde(rename = "1")]
    ManagedConfigurationAccepted {
        operation_id: EventOperationId,
        deployment_id: EventOperationId,
        revision: i64,
        generation: i64,
        session_epoch: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        memory_share_total_change: Option<MemoryShareTotalChange>,
    },
    /// SPEC §6.3 (W6): the deployment's routes and instances were removed
    /// after verified cleanup; its row remains as a tombstone.
    #[serde(rename = "1")]
    DeploymentDeleted {
        operation_id: EventOperationId,
        deployment_id: EventOperationId,
        revision: i64,
        session_epoch: i64,
    },
    /// SPEC §§6.1, 6.3, 9.1 (W5): one park or restore of an instance's
    /// retained launch, per persisted transition.
    #[serde(rename = "1")]
    ResidencyRecorded {
        transition: ResidencyTransition,
        operation_id: EventOperationId,
        deployment_id: EventOperationId,
        step_id: EventOperationId,
        session_epoch: i64,
        committed_epoch: Option<u64>,
    },
    #[serde(rename = "1")]
    CoordinatorSessionStarted { session_epoch: i64 },
    #[serde(rename = "1")]
    HostResourcePolicyBootstrapped {
        revision: i64,
        ledger_epoch: u64,
        session_epoch: i64,
    },
    #[serde(rename = "1")]
    HostResourcePolicyUpdated {
        operation_id: EventOperationId,
        previous_revision: i64,
        current_revision: i64,
        ledger_epoch: u64,
        session_epoch: i64,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        memory_changes: Vec<PolicyMemoryChange>,
    },
    /// ADR 0019: the embedded host's generated policy was replaced because
    /// the machine it describes changed shape, after every owner charged
    /// under the previous policy was released with verified cleanup.
    #[serde(rename = "1")]
    HostResourcePolicyMigrated {
        previous_revision: i64,
        current_revision: i64,
        ledger_epoch: u64,
        session_epoch: i64,
    },
    /// ADR 0008 (owner decision 2026-09-23): a host reported that a launch
    /// measured one of its engine installations to a different fingerprint
    /// than the one registered at agent start. Evidence only; whether the
    /// launch was refused is the host policy's (`installation_drift`).
    #[serde(rename = "1")]
    InstallationDriftFlagged {
        host_id: String,
        installation: String,
        registered_digest: String,
        observed_digest: String,
    },
    /// SPEC §§4.1, 13.3: an administrator revoked the host's identity. Its
    /// control session closes and new work stops; nothing it owns is released
    /// by this record.
    #[serde(rename = "1")]
    HostRevoked { host_id: String, host_name: String },
    /// ADR 0016: an administrator issued a single-use, short-lived invitation
    /// for a revoked host to re-enroll under its same identity. Nothing is
    /// restored by this record; the host stays revoked until it redeems it.
    #[serde(rename = "1")]
    HostRecoveryInvited {
        host_id: String,
        host_name: String,
        expires_unix: i64,
    },
    /// ADR 0016: a revoked host redeemed its recovery invitation. It holds a
    /// new certificate bound to the same host id; every older certificate
    /// stays revoked. Nothing it owns is released or re-proven by this record:
    /// its engines reopen only on a fresh probe (SPEC §13.2).
    #[serde(rename = "1")]
    HostRecovered { host_id: String, host_name: String },
    /// SPEC §4.3: a host drain intent whose request never completed (the
    /// server stopped between opening it and recording its Stops) expired
    /// after its deadline with no Stop of the host still open.
    #[serde(rename = "1")]
    HostDrainIntentExpired {
        host_id: String,
        drain_key: String,
        deadline_ms: i64,
    },
    /// SPEC §10, ADR 0013 §8 (W10): one transition of a request-driven switch.
    /// Victims are `deployment/instance`; each victim's park or stop is its
    /// own operation with its own events.
    #[serde(rename = "1")]
    SwitchRecorded {
        phase: SwitchPhase,
        switch_id: String,
        target_deployment: String,
        host: Option<String>,
        victims: Vec<String>,
        detail: String,
    },
    /// SPEC §10 (amended 2026-10-01): the engine reported quiescence after a
    /// client hung up, so the binding's cancelling leases closed. ADR 0031 §6,
    /// SPEC §10 (amended 2026-10-21): on an engine that reports no idle
    /// signal, or for a request the engine never answered before its
    /// cancellation, the verified exit of its instance at a stop closes them
    /// instead; the receipt names that stop and why.
    #[serde(rename = "1")]
    RequestCancellationAcknowledged {
        deployment_id: String,
        binding_id: String,
        count: usize,
        receipt: String,
    },
    /// ADR 0033 §§8, 9, 14: LMCache is off for one launch of an instance,
    /// with the closed reason and a bounded, redacted detail. Recorded once
    /// per launch and reason ([`crate::Store::record_lmcache_off`]).
    #[serde(rename = "1")]
    LmcacheOff {
        deployment_id: String,
        instance_index: u32,
        generation: i64,
        binding_id: String,
        host_id: String,
        reason: String,
        detail: String,
    },
    /// ADR 0033 §3: an instance's LMCache server exited while its engine
    /// served; the instance fails and recovers with a new server.
    #[serde(rename = "1")]
    LmcacheServerExited {
        deployment_id: String,
        instance_index: u32,
        generation: i64,
        binding_id: String,
        host_id: String,
        detail: String,
    },
    /// ADR 0034 §3a, §6: a `lmcache: required` launch runs LMCache outside
    /// the certified (qualified) set, with why. Once per launch.
    #[serde(rename = "1")]
    LmcacheUncertified {
        deployment_id: String,
        instance_index: u32,
        generation: i64,
        binding_id: String,
        host_id: String,
        detail: String,
    },
    /// ADR 0034 §4: a launch's automatic LMCache pool keeps fewer tokens
    /// than one full context, or admission shrank it to the host-KV room
    /// left; the detail is the warning. Once per launch.
    #[serde(rename = "1")]
    LmcachePoolShort {
        deployment_id: String,
        instance_index: u32,
        generation: i64,
        binding_id: String,
        host_id: String,
        detail: String,
    },
    /// ADR 0035 §1a, §13: a start of an instance under `topology: auto`
    /// chose a tensor-parallel size other than its previous start's (the
    /// host's cards, their limits or a measured figure changed), on the GPUs
    /// named by their host-local ids in rank order.
    #[serde(rename = "1")]
    TopologyAutoChanged {
        deployment_id: String,
        instance_index: u32,
        generation: i64,
        host_id: String,
        previous_tensor_parallel: u32,
        tensor_parallel: u32,
        devices: Vec<String>,
    },
    /// ADR 0032 §7: the deployment's limit was full of cancelled requests
    /// that settle only at their instance's next verified stop, so that
    /// instance's restart was accepted: the stop `operation_id`, whose
    /// verified exit settles the `count` held requests, then a start again.
    #[serde(rename = "1")]
    InstanceRestartedForHeldRequests {
        deployment_id: String,
        operation_id: String,
        instance_index: u32,
        generation: i64,
        count: usize,
    },
    /// ADR 0036 §6, EM4: a restarted embedding launch compared its fixed
    /// probe with the reference retained before stop, before dispatch opened.
    #[serde(rename = "1")]
    EmbeddingCanaryChecked {
        deployment_id: String,
        operation_id: String,
        instance_index: u32,
        generation: i64,
        incarnation: String,
        reference_generation: i64,
        reference_incarnation: String,
        probe_kind: String,
        probe_version: u32,
        reference_dimension: u32,
        observed_dimension: u32,
        relative_distance: Option<f64>,
        tolerance: f64,
        verdict: &'static str,
    },
}

/// SPEC §10 (W10): what a request-driven switch recorded.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SwitchPhase {
    /// A plan was chosen: the host and the victims to release there.
    Planned,
    /// The fairness window ended and the victims' admission closed.
    AdmissionClosed,
    /// Every victim drained and its park or stop completed on evidence.
    Released,
    /// The waiting deployment's instance is READY and dispatch is open.
    Completed,
    /// The switch failed; victims whose release was not accepted serve again.
    Failed,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LifecycleTransition {
    Accepted,
    Armed,
    OwnedLaunchAssociated,
    Ready,
    Uncertain,
    ExpiredUnarmed,
    /// Spec §6: a launch that failed after arm, released against gone evidence.
    LaunchFailed,
    /// SPEC §6.3 / T10: an accepted Stop interrupted initialization; all gone.
    LaunchStopped,
}
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OrdinaryCleanupTransition {
    #[serde(rename = "cleanup_accepted")]
    Accepted,
    #[serde(rename = "cleanup_armed")]
    Armed,
    #[serde(rename = "cleanup_completed")]
    Completed,
    /// Owner decision 2026-09-22: a drain Stop closed at its deadline before it
    /// was ever armed, so no effect was sent.
    #[serde(rename = "cleanup_expired_unarmed")]
    ExpiredUnarmed,
}
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UnarmedStopTransition {
    #[serde(rename = "unarmed_stop_accepted")]
    Accepted,
    #[serde(rename = "unarmed_stop_completed")]
    Completed,
}
/// SPEC §§6.1, 9.1 (W5): what a residency step recorded.
#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ResidencyTransition {
    ParkAccepted,
    ParkArmed,
    Parked,
    /// Refused before any effect; the launch stays Ready.
    ParkRefused,
    /// The effect's outcome is unknown; accounting is retained.
    ParkUncertain,
    RestoreAccepted,
    RestoreArmed,
    Restored,
    /// Refused before any effect; the launch stays parked.
    RestoreRefused,
    RestoreUncertain,
    /// Closed without any effect (deadline, or superseded by a stop).
    Cancelled,
}
#[derive(Clone)]
pub(crate) struct EventOperationId(String);
impl EventOperationId {
    pub(crate) fn generated(value: ulid::Ulid) -> Self {
        Self(value.to_string())
    }
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}
impl Serialize for EventOperationId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}
impl EventMetadata {
    fn kind(&self) -> &'static str {
        match self {
            Self::OperationCommandAccepted { .. } => "operation_command_accepted",
            Self::DesktopActionRecorded { outcome, .. } => match outcome.as_str() {
                "requested" => "desktop_action_requested",
                "accepted" => "desktop_action_accepted",
                _ => "desktop_action_refused",
            },
            Self::UnarmedStopRecorded { transition, .. } => match transition {
                UnarmedStopTransition::Accepted => "ordinary_unarmed_stop_accepted",
                UnarmedStopTransition::Completed => "ordinary_unarmed_stop_completed",
            },
            Self::OrdinaryCleanupRecorded { transition, .. } => match transition {
                OrdinaryCleanupTransition::Accepted => "ordinary_cleanup_accepted",
                OrdinaryCleanupTransition::Armed => "ordinary_cleanup_armed",
                OrdinaryCleanupTransition::Completed => "ordinary_cleanup_completed",
                OrdinaryCleanupTransition::ExpiredUnarmed => "ordinary_cleanup_expired_unarmed",
            },
            Self::LifecycleRecorded { transition, .. } => match transition {
                LifecycleTransition::Accepted => "initialize_accepted",
                LifecycleTransition::Armed => "initialize_armed",
                LifecycleTransition::OwnedLaunchAssociated => "owned_launch_associated",
                LifecycleTransition::Ready => "ready_committed",
                LifecycleTransition::Uncertain => "initialize_uncertain",
                LifecycleTransition::ExpiredUnarmed => "initialize_expired_unarmed",
                LifecycleTransition::LaunchFailed => "initialize_failed_released",
                LifecycleTransition::LaunchStopped => "initialize_stopped_released",
            },
            Self::ResidencyRecorded { transition, .. } => match transition {
                ResidencyTransition::ParkAccepted => "park_accepted",
                ResidencyTransition::ParkArmed => "park_armed",
                ResidencyTransition::Parked => "parked_committed",
                ResidencyTransition::ParkRefused => "park_refused",
                ResidencyTransition::ParkUncertain => "park_uncertain",
                ResidencyTransition::RestoreAccepted => "restore_accepted",
                ResidencyTransition::RestoreArmed => "restore_armed",
                ResidencyTransition::Restored => "restored_committed",
                ResidencyTransition::RestoreRefused => "restore_refused",
                ResidencyTransition::RestoreUncertain => "restore_uncertain",
                ResidencyTransition::Cancelled => "residency_cancelled",
            },
            Self::ManagedConfigurationAccepted { .. } => "managed_configuration_accepted",
            Self::DeploymentDeleted { .. } => "deployment_deleted",
            Self::CoordinatorSessionStarted { .. } => "coordinator_session_started",
            Self::HostResourcePolicyBootstrapped { .. } => "host_resource_policy_bootstrapped",
            Self::HostResourcePolicyUpdated { .. } => "host_resource_policy_updated",
            Self::HostResourcePolicyMigrated { .. } => "host_resource_policy_migrated",
            Self::InstallationDriftFlagged { .. } => "installation_drift_flagged",
            Self::InferenceKeyChanged { action, .. } => match action {
                crate::inference_keys::Action::Create => "inference_key_created",
                crate::inference_keys::Action::Revoke => "inference_key_revoked",
            },
            Self::HostRevoked { .. } => "host_revoked",
            Self::HostRecoveryInvited { .. } => "host_recovery_invited",
            Self::HostRecovered { .. } => "host_recovered",
            Self::HostDrainIntentExpired { .. } => "host_drain_intent_expired",
            Self::SwitchRecorded { phase, .. } => match phase {
                SwitchPhase::Planned => "switch_planned",
                SwitchPhase::AdmissionClosed => "switch_admission_closed",
                SwitchPhase::Released => "switch_released",
                SwitchPhase::Completed => "switch_completed",
                SwitchPhase::Failed => "switch_failed",
            },
            Self::RequestCancellationAcknowledged { .. } => "request_cancellation_acknowledged",
            Self::LmcacheOff { .. } => "lmcache_off",
            Self::LmcacheServerExited { .. } => "lmcache_server_exited",
            Self::LmcacheUncertified { .. } => "lmcache_uncertified",
            Self::LmcachePoolShort { .. } => "lmcache_pool_short",
            Self::TopologyAutoChanged { .. } => "topology_auto_changed",
            Self::InstanceRestartedForHeldRequests { .. } => "instance_restarted_for_held_requests",
            Self::EmbeddingCanaryChecked { .. } => "embedding_canary_checked",
        }
    }

    fn identifiers(&self) -> (Option<&str>, Option<&str>) {
        match self {
            Self::OperationCommandAccepted {
                operation_id,
                deployment_id,
                ..
            } => (Some(deployment_id.as_str()), Some(operation_id.as_str())),
            Self::DesktopActionRecorded {
                deployment_id,
                operation_id,
                ..
            } => (Some(deployment_id.as_str()), operation_id.as_deref()),
            Self::UnarmedStopRecorded {
                operation_id,
                deployment_id,
                ..
            }
            | Self::OrdinaryCleanupRecorded {
                operation_id,
                deployment_id,
                ..
            } => (Some(deployment_id.as_str()), Some(operation_id.as_str())),
            Self::LifecycleRecorded {
                operation_id,
                deployment_id,
                ..
            }
            | Self::ResidencyRecorded {
                operation_id,
                deployment_id,
                ..
            } => (Some(deployment_id.as_str()), Some(operation_id.as_str())),
            Self::ManagedConfigurationAccepted {
                operation_id,
                deployment_id,
                ..
            }
            | Self::DeploymentDeleted {
                operation_id,
                deployment_id,
                ..
            } => (Some(deployment_id.as_str()), Some(operation_id.as_str())),
            Self::CoordinatorSessionStarted { .. } => (None, None),
            Self::HostResourcePolicyBootstrapped { .. }
            | Self::HostResourcePolicyMigrated { .. } => (None, None),
            Self::HostResourcePolicyUpdated { operation_id, .. } => {
                (None, Some(operation_id.as_str()))
            }
            Self::InstallationDriftFlagged { .. }
            | Self::InferenceKeyChanged { .. }
            | Self::HostRevoked { .. }
            | Self::HostRecoveryInvited { .. }
            | Self::HostRecovered { .. }
            | Self::HostDrainIntentExpired { .. } => (None, None),
            Self::SwitchRecorded {
                target_deployment, ..
            } => (Some(target_deployment.as_str()), None),
            Self::RequestCancellationAcknowledged { deployment_id, .. }
            | Self::LmcacheOff { deployment_id, .. }
            | Self::LmcacheServerExited { deployment_id, .. }
            | Self::LmcacheUncertified { deployment_id, .. }
            | Self::LmcachePoolShort { deployment_id, .. }
            | Self::TopologyAutoChanged { deployment_id, .. } => {
                (Some(deployment_id.as_str()), None)
            }
            Self::EmbeddingCanaryChecked {
                deployment_id,
                operation_id,
                ..
            } => (Some(deployment_id.as_str()), Some(operation_id.as_str())),
            Self::InstanceRestartedForHeldRequests {
                deployment_id,
                operation_id,
                ..
            } => (Some(deployment_id.as_str()), Some(operation_id.as_str())),
        }
    }
}

impl crate::Store {
    /// ADR 0008 (owner decision 2026-09-23): journal one installation drift a
    /// host reported. Fields are bounded tokens (profile name, `sha256:`
    /// digests or `unmeasured`); anything else is refused.
    pub fn record_installation_drift(
        &self,
        host_id: &str,
        installation: &str,
        registered_digest: &str,
        observed_digest: &str,
    ) -> Result<(), crate::StoreError> {
        let token = |value: &str| {
            !value.is_empty()
                && value.len() <= 256
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
        };
        if ![host_id, installation, registered_digest, observed_digest]
            .into_iter()
            .all(token)
        {
            return Err(crate::StoreError::Conflict);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        append_event(
            &tx,
            &EventMetadata::InstallationDriftFlagged {
                host_id: host_id.into(),
                installation: installation.into(),
                registered_digest: registered_digest.into(),
                observed_digest: observed_digest.into(),
            },
        )
        .map_err(|_| crate::StoreError::Conflict)?;
        tx.commit()?;
        Ok(())
    }
}

/// ADR 0033 §§3, 8, 9: the launch an LMCache event is about: the instance, the
/// generation it runs, the launch's runtime binding and the host it runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LmcacheLaunch<'a> {
    pub deployment_id: &'a str,
    pub instance_index: u32,
    pub generation: i64,
    pub binding_id: &'a str,
    pub host_id: &'a str,
}

/// The most characters an LMCache event's detail keeps (the management
/// stream's bound on free text).
pub const MAX_LMCACHE_DETAIL_CHARS: usize = 512;

impl LmcacheLaunch<'_> {
    /// A ULID deployment, a non-negative generation, and the binding and
    /// host as bounded tokens; anything else is refused.
    fn valid(&self) -> bool {
        let token = |value: &str| {
            !value.is_empty()
                && value.len() <= 256
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
        };
        self.deployment_id.len() == 26
            && self.deployment_id.parse::<ulid::Ulid>().is_ok()
            && self.generation >= 0
            && token(self.binding_id)
            && token(self.host_id)
    }
}

/// SPEC §13.3, ADR 0033 §8: an event's detail as journaled: credentials in
/// any URL scrubbed, control characters (line breaks of an engine log's
/// last lines included) folded to spaces, and at most
/// [`MAX_LMCACHE_DETAIL_CHARS`] characters: a longer one keeps its end (an
/// engine log tail's last line is the error, found live in LC7), marked
/// `…` where it was cut. The host already passed it through the redacting
/// writer; this is the journal's own bound.
fn lmcache_detail(detail: &str) -> String {
    let folded: Vec<char> = keystone_domain::redact::redact_urls(detail)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let kept: String = if folded.len() > MAX_LMCACHE_DETAIL_CHARS {
        let cut = folded.len() - (MAX_LMCACHE_DETAIL_CHARS - 1);
        std::iter::once('…')
            .chain(folded[cut..].iter().copied())
            .collect()
    } else {
        folded.into_iter().collect()
    };
    kept.trim().to_owned()
}

impl crate::Store {
    /// ADR 0033 §§8, 9, 14: journal that LMCache is off for `launch`, with
    /// `reason` and `detail` (bounded and redacted, the reason's sentence
    /// when empty). Once per launch: a second report of the same reason for
    /// the same deployment, instance, generation and binding records nothing
    /// and returns `false`.
    pub fn record_lmcache_off(
        &self,
        launch: &LmcacheLaunch<'_>,
        reason: keystone_config::lmcache::LmcacheOffReason,
        detail: &str,
    ) -> Result<bool, crate::StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let recorded = lmcache_off_in(&tx, launch, reason, detail)?;
        tx.commit()?;
        Ok(recorded)
    }

    /// ADR 0033 §3: journal that `launch`'s LMCache server exited while its
    /// engine served, with a bounded, redacted `detail`.
    pub fn record_lmcache_server_exited(
        &self,
        launch: &LmcacheLaunch<'_>,
        detail: &str,
    ) -> Result<(), crate::StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        lmcache_server_exited_in(&tx, launch, detail)?;
        tx.commit()?;
        Ok(())
    }
}

/// [`crate::Store::record_lmcache_off`] inside the caller's transaction, so
/// the event commits with the lifecycle change it reports.
pub(crate) fn lmcache_off_in(
    tx: &Transaction<'_>,
    launch: &LmcacheLaunch<'_>,
    reason: keystone_config::lmcache::LmcacheOffReason,
    detail: &str,
) -> Result<bool, crate::StoreError> {
    if !launch.valid() {
        return Err(crate::StoreError::Conflict);
    }
    let detail = match lmcache_detail(detail) {
        detail if detail.is_empty() => reason.sentence().to_owned(),
        detail => detail,
    };
    let recorded: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM management_events
             WHERE kind='lmcache_off' AND deployment_id=?1
               AND json_extract(payload_json,'$.instance_index')=?2
               AND json_extract(payload_json,'$.generation')=?3
               AND json_extract(payload_json,'$.binding_id')=?4
               AND json_extract(payload_json,'$.reason')=?5)",
        params![
            launch.deployment_id,
            launch.instance_index,
            launch.generation,
            launch.binding_id,
            reason.code()
        ],
        |r| r.get(0),
    )?;
    if recorded {
        return Ok(false);
    }
    append_event(
        tx,
        &EventMetadata::LmcacheOff {
            deployment_id: launch.deployment_id.into(),
            instance_index: launch.instance_index,
            generation: launch.generation,
            binding_id: launch.binding_id.into(),
            host_id: launch.host_id.into(),
            reason: reason.code().into(),
            detail,
        },
    )
    .map_err(|_| crate::StoreError::Conflict)?;
    Ok(true)
}

/// [`crate::Store::record_lmcache_server_exited`] inside the caller's
/// transaction.
pub(crate) fn lmcache_server_exited_in(
    tx: &Transaction<'_>,
    launch: &LmcacheLaunch<'_>,
    detail: &str,
) -> Result<(), crate::StoreError> {
    if !launch.valid() {
        return Err(crate::StoreError::Conflict);
    }
    let detail = match lmcache_detail(detail) {
        detail if detail.is_empty() => "the LMCache server exited".to_owned(),
        detail => detail,
    };
    append_event(
        tx,
        &EventMetadata::LmcacheServerExited {
            deployment_id: launch.deployment_id.into(),
            instance_index: launch.instance_index,
            generation: launch.generation,
            binding_id: launch.binding_id.into(),
            host_id: launch.host_id.into(),
            detail,
        },
    )
    .map_err(|_| crate::StoreError::Conflict)?;
    Ok(())
}

/// ADR 0034 §§3a, 4: what a launch's LMCache runs with that the operator is
/// told once per launch, beside its plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LmcacheNote {
    /// `lmcache_uncertified`: on outside the certified set.
    Uncertified,
    /// `lmcache_pool_short`: the pool's warning.
    PoolShort,
}

impl LmcacheNote {
    fn kind(self) -> &'static str {
        match self {
            Self::Uncertified => "lmcache_uncertified",
            Self::PoolShort => "lmcache_pool_short",
        }
    }
}

/// Journal `note` for `launch` with a bounded, redacted `detail`, once per
/// launch: a second one for the same deployment, instance, generation and
/// binding records nothing and returns `false`.
pub(crate) fn lmcache_launch_note_in(
    tx: &Transaction<'_>,
    launch: &LmcacheLaunch<'_>,
    note: LmcacheNote,
    detail: &str,
) -> Result<bool, crate::StoreError> {
    if !launch.valid() {
        return Err(crate::StoreError::Conflict);
    }
    let detail = lmcache_detail(detail);
    if detail.is_empty() {
        return Err(crate::StoreError::Conflict);
    }
    let recorded: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM management_events
             WHERE kind=?5 AND deployment_id=?1
               AND json_extract(payload_json,'$.instance_index')=?2
               AND json_extract(payload_json,'$.generation')=?3
               AND json_extract(payload_json,'$.binding_id')=?4)",
        params![
            launch.deployment_id,
            launch.instance_index,
            launch.generation,
            launch.binding_id,
            note.kind()
        ],
        |r| r.get(0),
    )?;
    if recorded {
        return Ok(false);
    }
    let (deployment_id, instance_index, generation, binding_id, host_id) = (
        launch.deployment_id.to_owned(),
        launch.instance_index,
        launch.generation,
        launch.binding_id.to_owned(),
        launch.host_id.to_owned(),
    );
    let event = match note {
        LmcacheNote::Uncertified => EventMetadata::LmcacheUncertified {
            deployment_id,
            instance_index,
            generation,
            binding_id,
            host_id,
            detail,
        },
        LmcacheNote::PoolShort => EventMetadata::LmcachePoolShort {
            deployment_id,
            instance_index,
            generation,
            binding_id,
            host_id,
            detail,
        },
    };
    append_event(tx, &event).map_err(|_| crate::StoreError::Conflict)?;
    Ok(true)
}

pub(crate) fn append_event(
    tx: &Transaction<'_>,
    event: &EventMetadata,
) -> Result<i64, EventWriteError> {
    append_event_at(tx, event, now_ms())
}
fn append_event_at(
    tx: &Transaction<'_>,
    event: &EventMetadata,
    at: i64,
) -> Result<i64, EventWriteError> {
    if let EventMetadata::UnarmedStopRecorded {
        session_epoch,
        committed_epoch,
        ..
    } = event
    {
        if *session_epoch <= 0 || committed_epoch.is_some() {
            return Err(EventWriteError::InvalidMetadata);
        }
    }
    if let EventMetadata::OrdinaryCleanupRecorded {
        transition,
        committed_epoch,
        session_epoch,
        ..
    } = event
    {
        if *session_epoch <= 0
            || match transition {
                OrdinaryCleanupTransition::Completed => {
                    committed_epoch.is_none_or(|epoch| epoch == 0)
                }
                _ => committed_epoch.is_some(),
            }
        {
            return Err(EventWriteError::InvalidMetadata);
        }
    }
    let payload = serialize_bounded(event)?;
    let (deployment_id, operation_id) = event.identifiers();
    tx.execute("INSERT INTO management_events(recorded_at_ms,kind,deployment_id,operation_id,payload_json) VALUES(?1,?2,?3,?4,?5)", params![at,event.kind(),deployment_id,operation_id,payload])?;
    prune(tx, at)?;
    Ok(tx.last_insert_rowid())
}

fn serialize_bounded(value: &impl Serialize) -> Result<String, EventWriteError> {
    let payload = serde_json::to_string(value)?;
    if payload.len() > MAX_PAYLOAD {
        return Err(EventWriteError::PayloadTooLarge);
    }
    Ok(payload)
}
fn prune(tx: &Transaction<'_>, now: i64) -> rusqlite::Result<()> {
    let floor: Option<i64> = tx.query_row(
        "WITH kept AS (SELECT sequence,ROW_NUMBER() OVER(ORDER BY sequence DESC) n,SUM(length(CAST(payload_json AS BLOB))) OVER(ORDER BY sequence DESC) bytes FROM management_events WHERE recorded_at_ms>?1) SELECT MAX(sequence) FROM management_events WHERE sequence NOT IN(SELECT sequence FROM kept WHERE n<=?2 AND bytes<=?3)",
        params![now-MAX_AGE_MS,MAX_EVENTS,MAX_BYTES], |r| r.get(0))?;
    if let Some(floor) = floor {
        tx.execute("DELETE FROM management_events WHERE sequence<=?1", [floor])?;
        tx.execute(
            "UPDATE event_meta SET retained_after=MAX(retained_after,?1) WHERE singleton=1",
            [floor],
        )?;
    }
    Ok(())
}

impl crate::Store {
    pub fn events_after(
        &self,
        cursor: Option<&str>,
        limit: usize,
    ) -> Result<EventPage, EventReadError> {
        if limit == 0 || limit > MAX_REPLAY_PAGE_SIZE {
            return Err(EventReadError::InvalidLimit);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        prune(&tx, now_ms())?;
        let (incarnation, floor): (String, i64) = tx.query_row(
            "SELECT incarnation,retained_after FROM event_meta WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let high: i64 = tx.query_row(
            "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='management_events'),0)",
            [],
            |r| r.get(0),
        )?;
        let after = match cursor {
            None => floor,
            Some(c) => parse_cursor(c, &incarnation, floor, high)?,
        };
        let events = {
            let mut stmt = tx.prepare("SELECT sequence,recorded_at_ms,kind,deployment_id,operation_id,payload_json FROM management_events WHERE sequence>?1 ORDER BY sequence LIMIT ?2")?;
            let rows = stmt
                .query_map(params![after, limit as i64], |r| {
                    Ok(ManagementEvent {
                        cursor: EventCursor {
                            incarnation: incarnation.clone(),
                            sequence: r.get(0)?,
                        },
                        recorded_at_ms: r.get(1)?,
                        kind: r.get(2)?,
                        deployment_id: r.get(3)?,
                        operation_id: r.get(4)?,
                        payload_json: r.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        tx.commit()?;
        Ok(EventPage {
            events,
            high_water: EventCursor {
                incarnation,
                sequence: high,
            },
        })
    }
    pub fn rotate_event_incarnation_after_restore(&self) -> Result<EventCursor, EventReadError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let incarnation = ulid::Ulid::new().to_string();
        let high = tx.query_row(
            "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name='management_events'),0)",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE event_meta SET incarnation=?1 WHERE singleton=1",
            [&incarnation],
        )?;
        tx.commit()?;
        Ok(EventCursor {
            incarnation,
            sequence: high,
        })
    }
}
fn parse_cursor(
    value: &str,
    incarnation: &str,
    floor: i64,
    high: i64,
) -> Result<i64, EventReadError> {
    let (i, s) = value
        .rsplit_once(':')
        .ok_or(EventReadError::MalformedCursor)?;
    if i.parse::<ulid::Ulid>().is_err() || s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(EventReadError::MalformedCursor);
    }
    let s: i64 = s.parse().map_err(|_| EventReadError::MalformedCursor)?;
    if i != incarnation {
        return Err(EventReadError::WrongIncarnation);
    }
    if s > high {
        return Err(EventReadError::FutureCursor);
    }
    if s < floor {
        return Err(EventReadError::ExpiredCursor);
    }
    Ok(s)
}
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    // T47 T37 EM4 (ADR 0036 §6): restart evidence is operation-scoped and
    // stores only scalar measurements and identities, never a vector or input.
    #[test]
    fn embedding_canary_event_serializes_only_closed_measurements() {
        for (verdict, distance, dimension) in [("pass", Some(0.001), 2), ("fail", None, 3)] {
            let event = EventMetadata::EmbeddingCanaryChecked {
                deployment_id: "01BX5ZZKBKACTAV9WEVGEMMVRZ".into(),
                operation_id: "01BX5ZZKBKACTAV9WEVGEMMVS0".into(),
                instance_index: 0,
                generation: 3,
                incarnation: "launch-current".into(),
                reference_generation: 1,
                reference_incarnation: "launch-reference".into(),
                probe_kind: "embedding".into(),
                probe_version: 1,
                reference_dimension: 2,
                observed_dimension: dimension,
                relative_distance: distance,
                tolerance: 0.02,
                verdict,
            };
            assert_eq!(event.kind(), "embedding_canary_checked");
            assert_eq!(
                event.identifiers(),
                (
                    Some("01BX5ZZKBKACTAV9WEVGEMMVRZ"),
                    Some("01BX5ZZKBKACTAV9WEVGEMMVS0")
                )
            );
            assert_eq!(
                serde_json::to_value(&event).unwrap(),
                serde_json::json!({
                    "version":"1",
                    "deployment_id":"01BX5ZZKBKACTAV9WEVGEMMVRZ",
                    "operation_id":"01BX5ZZKBKACTAV9WEVGEMMVS0",
                    "instance_index":0,
                    "generation":3,
                    "incarnation":"launch-current",
                    "reference_generation":1,
                    "reference_incarnation":"launch-reference",
                    "probe_kind":"embedding",
                    "probe_version":1,
                    "reference_dimension":2,
                    "observed_dimension":dimension,
                    "relative_distance":distance,
                    "tolerance":0.02,
                    "verdict":verdict
                })
            );
        }
    }

    #[test]
    fn ordinary_cleanup_writer_rejects_epoch_without_completion_and_missing_commit() {
        use super::*;
        for (transition, epoch, valid) in [
            (OrdinaryCleanupTransition::Accepted, None, true),
            (OrdinaryCleanupTransition::Armed, None, true),
            (OrdinaryCleanupTransition::Completed, Some(7), true),
            (OrdinaryCleanupTransition::Accepted, Some(7), false),
            (OrdinaryCleanupTransition::Armed, Some(7), false),
            (OrdinaryCleanupTransition::Completed, None, false),
            (OrdinaryCleanupTransition::Completed, Some(0), false),
        ] {
            let store = crate::Store::open_in_memory().unwrap();
            let tx =
                Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate).unwrap();
            let id = ulid::Ulid::new();
            let result = append_event(
                &tx,
                &EventMetadata::OrdinaryCleanupRecorded {
                    transition,
                    operation_id: EventOperationId::generated(id),
                    deployment_id: EventOperationId::generated(id),
                    step_id: EventOperationId::generated(id),
                    session_epoch: 1,
                    committed_epoch: epoch,
                },
            );
            assert_eq!(result.is_ok(), valid);
            assert_eq!(
                tx.query_row("SELECT COUNT(*) FROM management_events", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                i64::from(valid)
            );
        }
    }
    use super::*;
    use crate::Store;
    fn seed(s: &Store, count: i64, bytes: usize, at: i64) {
        let tx = Transaction::new_unchecked(&s.conn, TransactionBehavior::Immediate).unwrap();
        let p = "x".repeat(bytes);
        for n in 1..=count {
            tx.execute("INSERT INTO management_events(sequence,recorded_at_ms,kind,payload_json) VALUES(?1,?2,'fixture',?3)",params![n,at,p]).unwrap();
        }
        tx.commit().unwrap()
    }
    #[test]
    fn limit_and_cursor_validation_are_distinct() {
        let s = Store::open_in_memory().unwrap();
        seed(&s, 3, 1, now_ms());
        assert!(matches!(
            s.events_after(None, 0),
            Err(EventReadError::InvalidLimit)
        ));
        assert!(matches!(
            s.events_after(None, 1001),
            Err(EventReadError::InvalidLimit)
        ));
        let p = s.events_after(None, 2).unwrap();
        assert_eq!(
            p.events
                .iter()
                .map(|e| e.cursor.sequence)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        let i = p.high_water.incarnation;
        assert!(matches!(
            s.events_after(Some("bad"), 1),
            Err(EventReadError::MalformedCursor)
        ));
        assert!(matches!(
            s.events_after(Some("00000000000000000000000000:0"), 1),
            Err(EventReadError::WrongIncarnation)
        ));
        assert!(matches!(
            s.events_after(Some(&format!("{i}:4")), 1),
            Err(EventReadError::FutureCursor)
        ));
        s.conn
            .execute("UPDATE event_meta SET retained_after=2", [])
            .unwrap();
        assert!(matches!(
            s.events_after(Some(&format!("{i}:1")), 1),
            Err(EventReadError::ExpiredCursor)
        ))
    }
    #[test]
    fn exact_retention_and_high_water() {
        let now = now_ms();
        let s = Store::open_in_memory().unwrap();
        seed(&s, 100_001, 1, now);
        let p = s.events_after(None, 1).unwrap();
        assert_eq!(
            (p.events[0].cursor.sequence, p.high_water.sequence),
            (2, 100_001)
        );
        s.conn.execute("DELETE FROM management_events", []).unwrap();
        assert_eq!(
            s.events_after(None, 1).unwrap().high_water.sequence,
            100_001
        );
        let s = Store::open_in_memory().unwrap();
        seed(&s, 4097, MAX_PAYLOAD, now);
        assert_eq!(
            s.events_after(None, 1).unwrap().events[0].cursor.sequence,
            2
        );
        let s = Store::open_in_memory().unwrap();
        seed(&s, 2, 1, now - 1);
        s.conn
            .execute(
                "UPDATE management_events SET recorded_at_ms=?1 WHERE sequence=1",
                [now - MAX_AGE_MS],
            )
            .unwrap();
        assert_eq!(
            s.events_after(None, 10)
                .unwrap()
                .events
                .iter()
                .map(|e| e.cursor.sequence)
                .collect::<Vec<_>>(),
            vec![2]
        )
    }
    #[test]
    fn rollback_restores_event_pruning_and_floor() {
        let s = Store::open_in_memory().unwrap();
        seed(&s, 100_000, 1, now_ms());
        {
            let tx = Transaction::new_unchecked(&s.conn, TransactionBehavior::Immediate).unwrap();
            append_event_at(
                &tx,
                &EventMetadata::CoordinatorSessionStarted { session_epoch: 1 },
                now_ms(),
            )
            .unwrap();
        }
        let got: (i64, i64) = s
            .conn
            .query_row(
                "SELECT COUNT(*),(SELECT retained_after FROM event_meta) FROM management_events",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(got, (100_000, 0))
    }
    #[test]
    fn rotation_invalidates_old_cursor_after_file_restore() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.sqlite3");
        let restored = dir.path().join("restored.sqlite3");
        let s = Store::open(&source).unwrap();
        s.begin_coordinator_session().unwrap();
        let old = s.events_after(None, 1).unwrap().high_water.to_string();
        drop(s);
        std::fs::copy(&source, &restored).unwrap();
        let restored = Store::open(&restored).unwrap();
        restored.rotate_event_incarnation_after_restore().unwrap();
        assert!(matches!(
            restored.events_after(Some(&old), 1),
            Err(EventReadError::WrongIncarnation)
        ))
    }
    #[test]
    fn non_monotonic_expiry_advances_a_prefix_floor() {
        let s = Store::open_in_memory().unwrap();
        let now = now_ms();
        seed(&s, 3, 1, now);
        s.conn
            .execute(
                "UPDATE management_events SET recorded_at_ms=?1 WHERE sequence IN(1,3)",
                [now - MAX_AGE_MS],
            )
            .unwrap();
        let p = s.events_after(None, 10).unwrap();
        assert!(p.events.is_empty());
        assert_eq!(
            (
                p.high_water.sequence,
                s.conn
                    .query_row("SELECT retained_after FROM event_meta", [], |r| r
                        .get::<_, i64>(0))
                    .unwrap()
            ),
            (3, 3)
        )
    }
    #[test]
    fn session_event_is_typed_redacted_and_versioned() {
        let s = Store::open_in_memory().unwrap();
        let session = s.begin_coordinator_session().unwrap();
        let e = s.events_after(None, 10).unwrap().events.pop().unwrap();
        assert_eq!(e.kind, "coordinator_session_started");
        assert_eq!(
            e.payload_json,
            format!(r#"{{"version":"1","session_epoch":{}}}"#, session.epoch())
        );
        assert_eq!((e.deployment_id, e.operation_id), (None, None))
    }
    #[test]
    fn session_reset_rolls_back_when_event_append_fails() {
        let s = Store::open_in_memory().unwrap();
        s.conn.execute_batch("CREATE TRIGGER reject_event BEFORE INSERT ON management_events BEGIN SELECT RAISE(ABORT,'reject'); END;").unwrap();
        assert!(s.begin_coordinator_session().is_err());
        let state: (i64, String) = s
            .conn
            .query_row(
                "SELECT epoch,session_id FROM coordinator_session WHERE singleton=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, (0, String::new()));
        assert_eq!(s.events_after(None, 1).unwrap().high_water.sequence, 0)
    }
    #[test]
    fn malformed_ulid_and_sequence_overflow_are_rejected() {
        let s = Store::open_in_memory().unwrap();
        let i = s.events_after(None, 1).unwrap().high_water.incarnation;
        assert!(matches!(
            s.events_after(Some("not-a-ulid:0"), 1),
            Err(EventReadError::MalformedCursor)
        ));
        assert!(matches!(
            s.events_after(Some(&format!("{i}:9223372036854775808")), 1),
            Err(EventReadError::MalformedCursor)
        ))
    }
    #[test]
    // T21 T22: ADR 0008. A reported installation drift is journaled as a
    // typed event; malformed fields are refused.
    fn installation_drift_is_journaled_as_a_typed_event() {
        let s = Store::open_in_memory().unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        s.record_installation_drift("host-1", "local", &digest, "unmeasured")
            .unwrap();
        let page = s.events_after(None, 10).unwrap();
        let event = page.events.last().unwrap();
        assert_eq!(event.kind, "installation_drift_flagged");
        let payload: serde_json::Value = serde_json::from_str(&event.payload_json).unwrap();
        assert_eq!(payload["installation"], "local");
        assert_eq!(payload["observed_digest"], "unmeasured");
        assert!(s
            .record_installation_drift("host-1", "local", &digest, "bad value")
            .is_err());
    }
    #[test]
    fn payload_limit_accepts_exact_bytes_and_rejects_one_more() {
        #[derive(Serialize)]
        struct Fixture {
            body: String,
        }

        let overhead = serde_json::to_string(&Fixture {
            body: String::new(),
        })
        .unwrap()
        .len();
        let exact = Fixture {
            body: "x".repeat(MAX_PAYLOAD - overhead),
        };
        assert_eq!(serialize_bounded(&exact).unwrap().len(), MAX_PAYLOAD);
        let oversized = Fixture {
            body: "x".repeat(MAX_PAYLOAD - overhead + 1),
        };
        assert!(matches!(
            serialize_bounded(&oversized),
            Err(EventWriteError::PayloadTooLarge)
        ))
    }

    const DEPLOYMENT: &str = "01BX5ZZKBKACTAV9WEVGEMMVRZ";

    fn launch(binding_id: &str, generation: i64) -> LmcacheLaunch<'_> {
        LmcacheLaunch {
            deployment_id: DEPLOYMENT,
            instance_index: 1,
            generation,
            binding_id,
            host_id: "host-a",
        }
    }

    fn lmcache_events(s: &Store) -> Vec<ManagementEvent> {
        s.events_after(None, 100)
            .unwrap()
            .events
            .into_iter()
            .filter(|e| e.kind.starts_with("lmcache_"))
            .collect()
    }

    #[test]
    // T45 (ADR 0034 §§3a, 4, 7): `lmcache_uncertified` and
    // `lmcache_pool_short` are journaled with the launch's identity and the
    // detail, associated with the deployment, once per launch each; another
    // binding is its own record; an invalid identity or an empty detail is
    // refused.
    fn lmcache_notes_are_recorded_once_per_launch() {
        let s = Store::open_in_memory().unwrap();
        let note = |launch: &LmcacheLaunch<'_>, note: LmcacheNote, detail: &str| {
            let tx = Transaction::new_unchecked(&s.conn, TransactionBehavior::Immediate).unwrap();
            let recorded = lmcache_launch_note_in(&tx, launch, note, detail);
            tx.commit().unwrap();
            recorded
        };
        let first = launch("01BX5ZZKBKACTAV9WEVGEMMVS4", 3);
        let why = "vLLM 0.32.0 / qwen3 / NVIDIA GB10 / deep is not in the qualified table";
        assert!(note(&first, LmcacheNote::Uncertified, why).unwrap());
        assert!(!note(&first, LmcacheNote::Uncertified, "again").unwrap());
        assert!(note(&first, LmcacheNote::PoolShort, "short").unwrap());
        assert!(!note(&first, LmcacheNote::PoolShort, "short").unwrap());
        assert!(note(
            &launch("01BX5ZZKBKACTAV9WEVGEMMVS5", 3),
            LmcacheNote::Uncertified,
            why
        )
        .unwrap());
        for bad in [
            LmcacheLaunch {
                host_id: "",
                ..first
            },
            launch(first.binding_id, -1),
        ] {
            assert!(note(&bad, LmcacheNote::PoolShort, "short").is_err());
        }
        assert!(note(
            &launch("01BX5ZZKBKACTAV9WEVGEMMVS6", 3),
            LmcacheNote::PoolShort,
            " "
        )
        .is_err());
        let events = lmcache_events(&s);
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "lmcache_uncertified",
                "lmcache_pool_short",
                "lmcache_uncertified"
            ]
        );
        assert_eq!(events[0].deployment_id.as_deref(), Some(DEPLOYMENT));
        let payload: serde_json::Value = serde_json::from_str(&events[0].payload_json).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"version": "1", "deployment_id": DEPLOYMENT,
                "instance_index": 1, "generation": 3,
                "binding_id": "01BX5ZZKBKACTAV9WEVGEMMVS4", "host_id": "host-a",
                "detail": why})
        );
    }

    #[test]
    // T45 (ADR 0033 §§8, 9, 14): `lmcache_off` is journaled with the launch's
    // identity and the reason, associated with the deployment; once per
    // launch and reason. A new generation or binding, or another reason, is
    // its own record.
    fn lmcache_off_is_recorded_once_per_launch() {
        use keystone_config::lmcache::LmcacheOffReason as R;
        let s = Store::open_in_memory().unwrap();
        let first = launch("01BX5ZZKBKACTAV9WEVGEMMVS4", 3);
        assert!(s
            .record_lmcache_off(&first, R::NotInstalled, "no lmcache-*.dist-info")
            .unwrap());
        assert!(!s
            .record_lmcache_off(&first, R::NotInstalled, "reported again")
            .unwrap());
        assert!(s
            .record_lmcache_off(&first, R::EngineStartFailed, "")
            .unwrap());
        assert!(s
            .record_lmcache_off(
                &launch("01BX5ZZKBKACTAV9WEVGEMMVS5", 4),
                R::NotInstalled,
                ""
            )
            .unwrap());
        let events = lmcache_events(&s);
        assert_eq!(events.len(), 3);
        let event = &events[0];
        assert_eq!(event.kind, "lmcache_off");
        assert_eq!(event.deployment_id.as_deref(), Some(DEPLOYMENT));
        assert_eq!(event.operation_id, None);
        let payload: serde_json::Value = serde_json::from_str(&event.payload_json).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"version": "1", "deployment_id": DEPLOYMENT,
                "instance_index": 1, "generation": 3,
                "binding_id": "01BX5ZZKBKACTAV9WEVGEMMVS4", "host_id": "host-a",
                "reason": "not_installed", "detail": "no lmcache-*.dist-info"})
        );
        // An empty detail is the reason's sentence.
        let payload: serde_json::Value = serde_json::from_str(&events[1].payload_json).unwrap();
        assert_eq!(payload["reason"], "engine_start_failed");
        assert_eq!(payload["detail"], "the engine did not start with LMCache");
    }

    #[test]
    // T45 (ADR 0033 §§3, 8; SPEC §13.3): the detail is bounded and redacted:
    // URL credentials scrubbed, line breaks folded, at most 512 characters,
    // the end of a longer one kept (an engine log tail's last line is its
    // error, LC7); a launch identity that is not well formed is refused.
    fn lmcache_event_detail_is_bounded_and_redacted() {
        use keystone_config::lmcache::LmcacheOffReason as R;
        let s = Store::open_in_memory().unwrap();
        let binding = "01BX5ZZKBKACTAV9WEVGEMMVS4";
        let detail = format!(
            "engine log:\n{}\nfetch https://user:hunter2@example.org/x?sig=abc failed\nAttributeError: 'UnifiedRadixCache' object has no attribute 'has_pending_cache_operations'\n",
            "é".repeat(600)
        );
        s.record_lmcache_server_exited(&launch(binding, 3), &detail)
            .unwrap();
        assert!(s
            .record_lmcache_off(&launch(binding, 3), R::EngineStartFailed, &detail)
            .unwrap());
        for event in lmcache_events(&s) {
            let payload: serde_json::Value = serde_json::from_str(&event.payload_json).unwrap();
            let text = payload["detail"].as_str().unwrap();
            assert!(
                !text.contains("hunter2") && !text.contains("sig=abc"),
                "{text}"
            );
            assert!(!text.contains('\n'), "{text}");
            assert!(text.starts_with('…'), "{text}");
            assert!(
                text.ends_with(
                    "fetch https://<redacted>@example.org/x?<redacted> failed AttributeError: 'UnifiedRadixCache' object has no attribute 'has_pending_cache_operations'"
                ),
                "{text}"
            );
            assert!(text.chars().count() <= MAX_LMCACHE_DETAIL_CHARS);
        }
        // A detail within the bound is kept whole.
        assert_eq!(lmcache_detail("engine log:\nboom"), "engine log: boom");
        let events = lmcache_events(&s);
        assert_eq!(events[0].kind, "lmcache_server_exited");
        assert_eq!(events[0].deployment_id.as_deref(), Some(DEPLOYMENT));
        s.record_lmcache_server_exited(&launch(binding, 3), "")
            .unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(&lmcache_events(&s)[2].payload_json).unwrap();
        assert_eq!(payload["detail"], "the LMCache server exited");

        for bad in [
            LmcacheLaunch {
                deployment_id: "not-a-ulid",
                ..launch(binding, 3)
            },
            launch("bad binding", 3),
            launch(binding, -1),
            LmcacheLaunch {
                host_id: "",
                ..launch(binding, 3)
            },
        ] {
            assert!(s.record_lmcache_off(&bad, R::HostOff, "").is_err());
            assert!(s.record_lmcache_server_exited(&bad, "").is_err());
        }
        assert_eq!(lmcache_events(&s).len(), 3);
    }
}
