//! ADR 0028 §12: parking and waking a multi-node engine group.
//!
//! Park and wake follow the deployment's effective residency, never the
//! engine (R34, [`GroupResidency`]). A `restart_only` group, on any engine
//! (every TensorFold group: its `group_support` admits nothing else), parks
//! by a group stop and wakes by a group relaunch: the store turns its park
//! into an ordinary stop of the instance, whose cleanup is the group stop
//! (`group_settlement::stop_group`), and its wake is a new activation
//! (`group_activation::activate_group`). A `deep` group (vLLM and SGLang)
//! parks and wakes here, as the effect of its armed park or restore step:
//!
//! - **Park.** The head's agent alone is sent `Park` (member id `head`), once:
//!   it invokes the engine's collective (`/sleep`, `/release_memory_occupation`)
//!   through the head's loopback control endpoint. The park settles only when
//!   every member's own host then reports the member at or below its parked
//!   budget: a vLLM member through the device memory its host's
//!   `process_residency` attributes to the member's recorded processes, a
//!   SGLang member through the saver-map facts its host reads from its own
//!   observation directory (R12; never a fallback to process sampling).
//!   Each member's own host also reports what the member's processes still
//!   hold, sampled after the head's reply: the park charges each member that
//!   residue (ADR 0028 §12 as amended 2026-10-15, ADR 0014 amendment A13).
//!   A member's charge moves to its parked budget only on its own report.
//! - **Wake.** The head's agent alone is sent `Restore`, once; every member's
//!   own host must report it resident again; the head must pass the 1-token
//!   readiness probe; and the canary (an 8-token completion through the head
//!   at temperature 0) must match the reference recorded at the plan's first
//!   readiness, judged by [`canary_matches`] alone. The wake then commits
//!   each member's own report observed after the canary passed (ADR 0028
//!   note of 2026-10-16), never one observed before its probes.
//!
//! The collective is never repeated. Found live 2026-10-15 (MN4): the head's
//! collective returns once every rank released, so each member's evidence is
//! awaited for a bounded window after the head's reply, and for a wake again
//! after its canary ([`MemberEvidence::window`]), never for the rest of the
//! step's deadline. A member that reports nothing of its own by then keeps
//! its full charge and is `uncertain` (`group_member_uncertain`); a member
//! still resident after a park, not resident after a wake, a head that fails
//! its readiness, or a canary that differs (`group_member_failed`,
//! `group_wake_mismatch`) fails the group. Either stops the group, each
//! member released only on its own host's evidence (ADR 0028 §11). CPU and
//! fake-engine tests only cover this; the live rows MN1–MN9 qualify it.
use crate::group_activation::{
    probe_head, GroupCtx, HeadEvidence, HeadLaunch, READINESS_PROBE_DEADLINE,
    READINESS_PROBE_TOKENS,
};
use crate::group_settlement::GroupTarget;
use keystone_config::effective::Residency;
use keystone_domain::group::{member_id, CommandIdentity, GroupEngine, MemberKey};
use keystone_protocol::{
    execution::{MemberAction, MemberCommand},
    pb,
};
use keystone_store::{
    groups::StoredCanary,
    ordinary_lifecycle::park::{ArmedMember, MemberResidency, MemberResidue, ResidencyKind},
};
use std::{collections::BTreeMap, time::Duration};

/// ADR 0028 §12 (decided 2026-10-06): the wake canary asks the head for this
/// many tokens, at temperature 0, through the same probe as readiness.
pub const CANARY_TOKENS: u32 = 8;
/// ADR 0028 §12: the canary probe's bound.
pub const CANARY_DEADLINE: Duration = READINESS_PROBE_DEADLINE;
/// How often each member's own host is asked again for its report while a
/// park or wake waits for it.
pub const MEMBER_EVIDENCE_POLL: Duration = Duration::from_millis(100);
/// Time kept back from the step's deadline to record its outcome.
pub const EVIDENCE_MARGIN: Duration = Duration::from_millis(500);
/// ADR 0028 note of 2026-10-16: how much younger than the observation TTL
/// every report handed to the commit must be, for the time the commit takes
/// to reach the store (at most half the TTL).
pub const FRESHNESS_MARGIN: Duration = Duration::from_millis(300);

/// ADR 0028 §12 (found live 2026-10-15, MN4): how long each member's own
/// evidence is awaited once the head's collective answered, and how long
/// after that answer a host's process sample is certainly newer than it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemberEvidence {
    /// From the head's reply, and for the reports a wake commits from its
    /// canary. The collective returns only once every rank acted, and every
    /// member host reports its processes every 2 s and its saver maps every
    /// 2 s (reads bounded at 6 s): a member that says nothing of its own for
    /// this long will not, and is uncertain.
    pub window: Duration,
    /// A host's `process_residency` sample is up to its `MAX_AGE` (5 s) old
    /// when reported, and its `nvidia-smi` read up to `BOUND` (3 s) long, so a
    /// report observed this long after the head's reply carries a sample
    /// taken after it: the parked residue a park charges.
    pub sample_lag: Duration,
}

impl Default for MemberEvidence {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(60),
            sample_lag: Duration::from_secs(8),
        }
    }
}

/// ADR 0028 §12 (decided 2026-10-06, revisited at MN4 with live evidence):
/// the rule a wake's canary is judged by. Today one rule exists, exact token
/// equality: the woken group generates, at temperature 0, exactly the tokens
/// it generated for the same prompt at first readiness. A tolerance rule
/// later is a new variant here and one arm in [`canary_matches`], nothing
/// else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanaryRule {
    ExactTokens,
}

/// The canary rule in force (see [`CanaryRule`]).
pub const CANARY_RULE: CanaryRule = CanaryRule::ExactTokens;

/// ADR 0028 §12: the canary's reference, recorded at the plan's first
/// readiness: the head probe's fixed prompt and the tokens it generated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanaryReference {
    pub prompt: String,
    pub tokens: Vec<u32>,
}

/// ADR 0028 §12 (decided 2026-10-06): the one comparison of a wake's canary
/// with its reference, under [`CANARY_RULE`].
pub fn canary_matches(reference: &CanaryReference, observed: &[u32]) -> bool {
    match CANARY_RULE {
        CanaryRule::ExactTokens => reference.tokens == observed,
    }
}

/// ADR 0028 §12 (R34): how a group parks and wakes, from its effective
/// residency alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupResidency {
    /// The head's collective, each member settled on its own host's report.
    Deep,
    /// A group stop, and a group relaunch.
    RestartOnly,
}

impl GroupResidency {
    /// The group's residency: `restart_only` when any member's own host
    /// resolved it so, `deep` otherwise.
    pub fn of(members: &[ArmedMember]) -> Self {
        if members
            .iter()
            .any(|m| m.residency == Residency::RestartOnly)
        {
            Self::RestartOnly
        } else {
            Self::Deep
        }
    }
}

/// Why a group park or wake did not settle. Every variant but `Refused`
/// stops the group (ADR 0028 §11, §12).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GroupResidencyError {
    /// The member's own host reported nothing by the deadline (the head's
    /// collective unanswered included, as rank 0): its charge stays whole.
    #[error("group_member_uncertain: rank {rank} reported nothing of its own")]
    MemberSilent { rank: u32 },
    /// Review Focus 4: the head's call succeeded but this rank still holds
    /// its memory after the park.
    #[error("group_member_failed: rank {rank} is still resident after the park")]
    MemberResident { rank: u32 },
    /// The rank's memory did not come back after the wake.
    #[error("group_member_failed: rank {rank} is not resident after the wake")]
    MemberAsleep { rank: u32 },
    /// The woken head failed its readiness probe.
    #[error("group_member_failed: the head is not ready after the wake: {0}")]
    HeadNotReady(String),
    /// The canary's tokens differ from the reference.
    #[error("group_wake_mismatch: the canary differs from its reference")]
    CanaryMismatch,
    /// Every member reported, but the store did not accept the evidence
    /// (its freshness at commit, a request leased meanwhile, a fence moved):
    /// it proves nothing of any one rank, so no rank is named and every
    /// charge stays whole.
    #[error("group_member_uncertain: the members' reports were not accepted: {0}")]
    Unproven(String),
    /// The head refused before any effect: nothing changed.
    #[error("{code}: {reason}")]
    Refused { code: String, reason: String },
}

impl GroupResidencyError {
    /// The closed code (spec §16).
    pub fn code(&self) -> &str {
        match self {
            Self::MemberSilent { .. } | Self::Unproven(_) => "group_member_uncertain",
            Self::MemberResident { .. } | Self::MemberAsleep { .. } | Self::HeadNotReady(_) => {
                "group_member_failed"
            }
            Self::CanaryMismatch => "group_wake_mismatch",
            Self::Refused { code, .. } => code,
        }
    }

    /// The rank the group failed at, for a failure (not an uncertainty or a
    /// refusal).
    pub fn failed_rank(&self) -> Option<u32> {
        match self {
            Self::MemberResident { rank } | Self::MemberAsleep { rank } => Some(*rank),
            Self::HeadNotReady(_) | Self::CanaryMismatch => Some(0),
            Self::MemberSilent { .. } | Self::Unproven(_) | Self::Refused { .. } => None,
        }
    }
}

/// One armed group park or wake: the group, its armed members, the head's
/// launch, the step it runs under, how its members' evidence is awaited and
/// how long a report stays fresh for the step's commit.
#[derive(Debug, Clone)]
pub struct ResidencyTarget {
    pub group: GroupTarget,
    pub members: Vec<ArmedMember>,
    pub step_id: String,
    pub deadline_ms: i64,
    pub evidence: MemberEvidence,
    /// The observation TTL the store checks each report against when it
    /// commits the step (`Store::group_residency_observation_ttl`).
    pub observation_ttl: Duration,
}

impl ResidencyTarget {
    fn head(&self) -> Result<HeadLaunch, GroupResidencyError> {
        let head = self.group.plan.head();
        let owned_handle = self
            .members
            .iter()
            .find(|m| m.rank == 0)
            .and_then(|m| m.launch_handle.clone())
            .ok_or(GroupResidencyError::MemberSilent { rank: 0 })?;
        Ok(HeadLaunch {
            plan: self.group.plan.clone(),
            deployment_id: self.group.deployment_id.clone(),
            revision: self.group.revision,
            operation_id: self.group.operation_id.clone(),
            owned_handle,
            profile_fingerprint: head.profile_fingerprint.clone(),
        })
    }
}

/// ADR 0028 §12, SPEC §11: the lead agent invokes each collective once. A
/// `deep` group parks: the head's agent alone is sent `Park`, once, then
/// every member's own host must report it at or below its parked budget, and
/// what its processes still hold, within the evidence window. Returns each
/// member's report. A `restart_only` group never reaches here: its park is a
/// group stop (the store accepts it as one, as do switching and the idle
/// policy).
pub async fn park_group(
    ctx: &GroupCtx,
    target: &ResidencyTarget,
) -> Result<Vec<MemberResidency>, GroupResidencyError> {
    if GroupResidency::of(&target.members) == GroupResidency::RestartOnly {
        return Err(restart_only(ResidencyKind::Park));
    }
    let since = (ctx.clock)().unwrap_or_default();
    // ADR 0028 §12, SPEC §11: the lead agent invokes each collective once.
    let reply = head_residency(ctx, target, ResidencyKind::Park).await?;
    expect(&reply, ResidencyKind::Park)?;
    collect(ctx, target, ResidencyKind::Park, since).await
}

/// ADR 0028 §12: a `deep` group wakes: the head's agent alone is sent
/// `Restore`, once; every member's own host must report it resident; the
/// head must pass its readiness probe; and the canary must match the
/// reference recorded at first readiness. With no reference recorded (its
/// recording failed at first readiness) this wake records one and passes.
/// Returns each member's own report observed after the canary passed.
pub async fn wake_group(
    ctx: &GroupCtx,
    target: &ResidencyTarget,
) -> Result<Vec<MemberResidency>, GroupResidencyError> {
    if GroupResidency::of(&target.members) == GroupResidency::RestartOnly {
        return Err(restart_only(ResidencyKind::Restore));
    }
    let since = (ctx.clock)().unwrap_or_default();
    // ADR 0028 §12, SPEC §11: the lead agent invokes each collective once.
    // ADR 0028 §12 (decided 2026-10-06): SGLang's wake posts the head's model
    // path to every rank and each rank loads it from its own disk, which is
    // why a deep SGLang group whose members' paths differ is refused at
    // activation (`group_model_path_mismatch`, `check_member_paths`).
    let reply = head_residency(ctx, target, ResidencyKind::Restore).await?;
    expect(&reply, ResidencyKind::Restore)?;
    // Every member resident on its own host's report before the head is
    // probed: a rank still asleep fails the group at that rank.
    collect(ctx, target, ResidencyKind::Restore, since).await?;
    let head = target.head()?;
    probe_head(ctx, &head, READINESS_PROBE_TOKENS, READINESS_PROBE_DEADLINE)
        .await
        .map_err(|error| GroupResidencyError::HeadNotReady(error.to_string()))?;
    // ADR 0028 §12: the canary compares token ids only; an answer without
    // them (text alone, HeadEvidence::Text) proves no wake.
    let observed = probe_head(ctx, &head, CANARY_TOKENS, CANARY_DEADLINE)
        .await
        .map_err(|error| GroupResidencyError::HeadNotReady(error.to_string()))?
        .into_tokens()
        .ok_or_else(|| {
            GroupResidencyError::HeadNotReady("the canary answered no token ids".into())
        })?;
    match canary_reference(ctx, &target.group) {
        Some(reference) if !canary_matches(&reference, &observed) => {
            return Err(GroupResidencyError::CanaryMismatch)
        }
        Some(_) => {}
        // The first readiness recorded none: this wake's output becomes the
        // reference, as at first readiness.
        None => store_canary(ctx, &target.group, observed),
    }
    // ADR 0028 note of 2026-10-16 (found live 2026-10-15, MN4): the store
    // commits reports observed within each host's observation TTL (2 s by
    // default), and the probes can outlast it (an SGLang head right after
    // reloading its weights), so the reports read before them were stale at
    // the commit and the wake ended uncertain. The wake commits each
    // member's own report observed after its canary passed, under the same
    // rules and window as the first.
    let since = (ctx.clock)().unwrap_or_default();
    collect(ctx, target, ResidencyKind::Restore, since).await
}

/// ADR 0028 §12 (decided 2026-10-06): record the canary's reference at the
/// plan's first readiness, after the 1-token readiness probe: one 8-token
/// completion through the head at temperature 0. A probe or a store write
/// that fails records nothing and the group stays ready; its next wake
/// records the reference instead of comparing.
pub async fn record_canary(ctx: &GroupCtx, head: &HeadLaunch, instance_index: u32) {
    let Some(tokens) = probe_head(ctx, head, CANARY_TOKENS, CANARY_DEADLINE)
        .await
        .ok()
        .and_then(HeadEvidence::into_tokens)
    else {
        return;
    };
    let target = GroupTarget {
        deployment_id: head.deployment_id.clone(),
        instance_index,
        revision: head.revision,
        operation_id: head.operation_id.clone(),
        plan: head.plan.clone(),
    };
    store_canary(ctx, &target, tokens);
}

fn store_canary(ctx: &GroupCtx, target: &GroupTarget, tokens: Vec<u32>) {
    if let Ok(o) = ctx.owner.lock() {
        let _ = o.store().record_canary_reference(
            &target.deployment_id,
            target.instance_index,
            target.plan.generation(),
            &StoredCanary {
                prompt: keystone_adapters::completion_probe::PROMPT.to_owned(),
                tokens,
            },
        );
    }
}

fn canary_reference(ctx: &GroupCtx, target: &GroupTarget) -> Option<CanaryReference> {
    let o = ctx.owner.lock().ok()?;
    o.store()
        .canary_reference(
            &target.deployment_id,
            target.instance_index,
            target.plan.generation(),
        )
        .ok()
        .flatten()
        .map(|stored| CanaryReference {
            prompt: stored.prompt,
            tokens: stored.tokens,
        })
}

fn restart_only(kind: ResidencyKind) -> GroupResidencyError {
    GroupResidencyError::Refused {
        code: format!("{}_refused", kind.operation_kind()),
        reason: "a restart_only group parks by a group stop and wakes by a group relaunch".into(),
    }
}

/// The head's one `Park` or `Restore`, under the step's own id (an identical
/// resend replays on the head's agent; this sends it once).
async fn head_residency(
    ctx: &GroupCtx,
    target: &ResidencyTarget,
    kind: ResidencyKind,
) -> Result<pb::MemberExecutionResult, GroupResidencyError> {
    let head = target.head()?;
    let member = target.group.plan.head();
    let owned_handle = head.owned_handle.clone();
    let mut command = MemberCommand {
        identity: CommandIdentity {
            controller_id: ctx.hosts.controller_id(),
            member: MemberKey {
                host_id: member.member.host_id.clone(),
                member_id: member_id(0),
            },
            deployment_id: target.group.deployment_id.clone(),
            operation_id: target.group.operation_id.clone(),
            command_id: target.step_id.clone(),
            step_id: target.step_id.clone(),
            generation: target.group.plan.generation(),
            revision: target.group.revision,
            deadline_ms: target.deadline_ms,
            payload_digest: [0; 32],
            expected_state: match kind {
                ResidencyKind::Park => "ready",
                ResidencyKind::Restore => "parked",
            }
            .into(),
            profile_fingerprint: head.profile_fingerprint.clone(),
            // ADR 0028 §2: a group has one instance.
            instance_index: 0,
        },
        action: match kind {
            ResidencyKind::Park => MemberAction::Park { owned_handle },
            ResidencyKind::Restore => MemberAction::Restore {
                owned_handle,
                // Task 13: the plan's checkpoint fingerprint is the agreed
                // checkpoint digest every member measured.
                checkpoint_digest: member.checkpoint_fingerprint.clone(),
            },
        },
    };
    command.identity.payload_digest = command.canonical_digest();
    let bound = remaining(ctx, target.deadline_ms);
    match tokio::time::timeout(bound, ctx.hosts.execute(command)).await {
        Ok(Ok(reply)) => Ok(reply),
        // Unanswered: the collective's outcome is unknown; nothing is
        // resent (SPEC §13.2).
        _ => Err(GroupResidencyError::MemberSilent { rank: 0 }),
    }
}

/// What the head's reply proves: the collective ran (`parked` or
/// `restored`), it was refused before any effect (`unchanged`), or its
/// outcome is unknown (the head's member is then uncertain).
fn expect(
    reply: &pb::MemberExecutionResult,
    kind: ResidencyKind,
) -> Result<(), GroupResidencyError> {
    let state = reply.residency.as_ref().map(|r| r.state.as_str());
    match (kind, state) {
        (ResidencyKind::Park, Some("parked"))
            if reply.state == "completed" && reply.claim_retained && !reply.model_usable =>
        {
            Ok(())
        }
        (ResidencyKind::Restore, Some("restored"))
            if reply.state == "completed" && reply.claim_retained && reply.model_usable =>
        {
            Ok(())
        }
        (_, Some("unchanged")) if reply.state == "completed" => Err(GroupResidencyError::Refused {
            code: format!("{}_refused", kind.operation_kind()),
            reason: if reply.refused.is_empty() {
                "the head refused before any effect".into()
            } else {
                format!("the head refused before any effect ({})", reply.refused)
            },
        }),
        _ => Err(GroupResidencyError::MemberSilent { rank: 0 }),
    }
}

fn remaining(ctx: &GroupCtx, deadline_ms: i64) -> Duration {
    let now = (ctx.clock)().unwrap_or(deadline_ms);
    Duration::from_millis(u64::try_from(deadline_ms.saturating_sub(now)).unwrap_or(0))
}

/// ADR 0028 §12 (R12): every member's own host's report observed at or after
/// `since`, asked again until each one settles the transition or the evidence
/// window (from the head's reply, or from a wake's canary;
/// [`MemberEvidence::window`], within the step's deadline less the time to
/// record it) passes. A park needs every member at or below its parked
/// budget and the residue its processes hold, sampled after the head's
/// reply; a wake every member above its parked budget. When the window ends,
/// a member that reported but is still resident (or not resident) fails the
/// group; one that reported nothing of its own is silent: every charge stays
/// as it was and the group is stopped (found live 2026-10-15, MN4: a member
/// whose evidence could not be read held the group `parking` for the whole
/// 15-minute step).
///
/// ADR 0028 note of 2026-10-16 (found live at MN4, SGLang): the store commits
/// a report only while it is younger than the step's observation TTL, and
/// the members settle at different times (each host pushes its reports on
/// its own period), so a member's first settling report could be stale by
/// the time the last member settled. Every member is asked again on every
/// round, settled ones included, and the reports are returned only when
/// each member's latest one settles and is younger than the TTL less
/// [`FRESHNESS_MARGIN`]. A member whose report never is both by the end of
/// the window has said nothing fresh of its own: it is silent.
async fn collect(
    ctx: &GroupCtx,
    target: &ResidencyTarget,
    kind: ResidencyKind,
    since: i64,
) -> Result<Vec<MemberResidency>, GroupResidencyError> {
    let engine = target.group.plan.engine();
    // The head's collective answered just now: a process sample observed
    // `sample_lag` after this was taken after it.
    let replied = (ctx.clock)().unwrap_or(since).max(since);
    let residue_after = replied
        .saturating_add(i64::try_from(target.evidence.sample_lag.as_millis()).unwrap_or(i64::MAX));
    // The store's rule (`fresh`): observed no later than the commit, and no
    // more than the TTL before it.
    let max_age = i64::try_from(
        target
            .observation_ttl
            .saturating_sub(FRESHNESS_MARGIN.min(target.observation_ttl / 2))
            .as_millis(),
    )
    .unwrap_or(i64::MAX);
    let judged = |report: &MemberResidency, member: &ArmedMember| match kind {
        ResidencyKind::Park => report.released(member),
        ResidencyKind::Restore => report.resident(member),
    };
    let settles = |report: &MemberResidency, member: &ArmedMember| {
        judged(report, member) && (kind == ResidencyKind::Restore || report.residue.is_some())
    };
    let accepted = |report: &MemberResidency, member: &ArmedMember, now: i64| {
        let age = now.saturating_sub(report.observed_at_ms);
        settles(report, member) && (0..=max_age).contains(&age)
    };
    let bound = remaining(ctx, target.deadline_ms)
        .saturating_sub(EVIDENCE_MARGIN)
        .min(target.evidence.window);
    let until = tokio::time::Instant::now() + bound;
    let mut latest: BTreeMap<u32, MemberResidency> = BTreeMap::new();
    loop {
        let reports = futures::future::join_all(target.members.iter().map(|m| {
            member_report(
                ctx,
                &target.group.deployment_id,
                engine,
                kind,
                m,
                since,
                residue_after,
            )
        }))
        .await;
        for mut report in reports.into_iter().flatten() {
            match latest.get(&report.rank) {
                // Never an older report over a newer one.
                Some(kept) if kept.observed_at_ms > report.observed_at_ms => continue,
                // A residue measured after the head's reply stays measured
                // when this round's process sample could not be read.
                Some(kept) if report.residue.is_none() => report.residue = kept.residue,
                _ => {}
            }
            latest.insert(report.rank, report);
        }
        let now = (ctx.clock)().unwrap_or(i64::MAX);
        if target
            .members
            .iter()
            .all(|m| latest.get(&m.rank).is_some_and(|r| accepted(r, m, now)))
        {
            return Ok(target
                .members
                .iter()
                .filter_map(|m| latest.remove(&m.rank))
                .collect());
        }
        if tokio::time::Instant::now() >= until {
            // Review Focus 4: a member proven still holding (or not holding)
            // its memory fails the group; otherwise the first one that said
            // nothing fresh of its own (no report, no residue of its
            // processes, or none young enough to commit).
            let unsettled = target
                .members
                .iter()
                .find(|m| latest.get(&m.rank).is_some_and(|report| !judged(report, m)));
            return Err(match (unsettled, kind) {
                (Some(m), ResidencyKind::Park) => {
                    GroupResidencyError::MemberResident { rank: m.rank }
                }
                (Some(m), ResidencyKind::Restore) => {
                    GroupResidencyError::MemberAsleep { rank: m.rank }
                }
                (None, _) => GroupResidencyError::MemberSilent {
                    rank: target
                        .members
                        .iter()
                        .find(|m| !latest.get(&m.rank).is_some_and(|r| accepted(r, m, now)))
                        .map_or(0, |m| m.rank),
                },
            });
        }
        tokio::time::sleep(MEMBER_EVIDENCE_POLL.min(until - tokio::time::Instant::now())).await;
    }
}

/// What `member`'s own processes hold in one of its host's `process_residency`
/// samples: `None` when the sample names none of its recorded processes.
fn own_residue(
    member: &ArmedMember,
    residents: &[keystone_domain::resources::ProcessResident],
) -> Option<MemberResidue> {
    let own: Vec<_> = residents
        .iter()
        .filter(|r| {
            member
                .identities
                .iter()
                .any(|p| p.pid == r.pid && p.boot_id == r.boot_id && p.start_ticks == r.start_ticks)
        })
        .collect();
    (!own.is_empty()).then(|| MemberResidue {
        device_bytes: own
            .iter()
            .map(|r| r.device_bytes)
            .fold(0_i64, i64::saturating_add),
        bytes: own.iter().map(|r| r.bytes).fold(0_i64, i64::saturating_add),
    })
}

/// ADR 0028 §12 (R12): one member's residency, reported by its own host only
/// and observed after the collective was sent. vLLM: the device memory the
/// host's `process_residency` attributes to the member's recorded processes
/// (a sample naming none of them is no report): what the collective releases
/// and restores, never their anonymous pages, which a parked engine keeps
/// (found live 2026-10-15, MN4). SGLang: the saver-map facts the host reads
/// from its own observation directory for the member; never process
/// sampling. TensorFold never parks. For a park, the report also carries the
/// residue the member's processes hold in a sample observed at or after
/// `residue_after` (ADR 0014 amendment A13), which the park charges.
async fn member_report(
    ctx: &GroupCtx,
    deployment_id: &str,
    engine: GroupEngine,
    kind: ResidencyKind,
    member: &ArmedMember,
    since: i64,
    residue_after: i64,
) -> Option<MemberResidency> {
    let processes = || async {
        let (observed, residents) = tokio::time::timeout(
            MEMBER_EVIDENCE_POLL.max(Duration::from_secs(1)),
            ctx.observations
                .observe_with_residents(member.host_id.clone()),
        )
        .await
        .ok()?
        .ok()?;
        let observed_at = observed.iter().map(|o| o.sampled_at_ms).min()?;
        Some((own_residue(member, &residents)?, observed_at))
    };
    let fresh_residue = |sample: Option<(MemberResidue, i64)>| {
        sample.and_then(|(residue, at)| (at >= residue_after).then_some(residue))
    };
    let (resident_bytes, observed_at_ms, residue) = match engine {
        GroupEngine::Vllm => {
            let (own, observed_at) = processes().await?;
            (
                own.device_bytes,
                observed_at,
                fresh_residue(Some((own, observed_at))),
            )
        }
        GroupEngine::Sglang => {
            let (mapped, observed_at) = ctx.hosts.saver_mapped(deployment_id, member).await.ok()?;
            let residue = match kind {
                ResidencyKind::Park => fresh_residue(processes().await),
                ResidencyKind::Restore => None,
            };
            (mapped, observed_at, residue)
        }
        GroupEngine::Tensorfold => return None,
    };
    (observed_at_ms >= since).then(|| MemberResidency {
        rank: member.rank,
        host_id: member.host_id.clone(),
        resident_bytes,
        observed_at_ms,
        residue,
    })
}
