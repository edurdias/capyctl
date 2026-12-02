//! Releasing a launch that failed after its step armed.
//!
//! Spec §6: once a step arms, a reservation, a port lease, a binding and an engine
//! key exist. When the launch then fails, all of that must be given up in one
//! transaction, and only against proof that every process the launch recorded is
//! gone. The guards are those of ordinary cleanup, less the step-deadline bound.
use super::*;
use crate::lifecycle::completion::{identities, nonempty_receipt};
use capyctl_domain::completion::{CleanupEvidence, ProcessIdentity};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum EvidenceKind {
    FailedLaunchReleased,
    StoppedLaunchReleased,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Gone {
    version: u8,
    kind: EvidenceKind,
    step_id: String,
    binding_id: String,
    incarnation: String,
    identities: Vec<IdentityDto>,
    observed_at_ms: i64,
    receipt: String,
}

/// The one encoding of this evidence. Replay compares these bytes, so every field
/// the guard reads is inside them and nothing else is.
fn evidence_value(id: &str, e: &CleanupEvidence, stopped: bool) -> Result<String, LifecycleError> {
    nonempty_receipt(&e.receipt)?;
    encode(&Gone {
        version: 1,
        kind: if stopped {
            EvidenceKind::StoppedLaunchReleased
        } else {
            EvidenceKind::FailedLaunchReleased
        },
        step_id: id.into(),
        binding_id: e.binding_id.clone(),
        incarnation: e.incarnation.clone(),
        identities: identity_dtos(&canonical_members_or_empty(&e.identities)?),
        observed_at_ms: e.observed_at_ms,
        receipt: e.receipt.clone(),
    })
}

/// Spec §6: the identity sets a failing launch can have recorded are the ones its
/// launch path is able to write. Nothing at all, when the gate never opened. The
/// API process alone, because a durable launcher records that identity as soon as
/// the process exists. Or the full canonical set, once the launch was associated.
/// ADR 0033 §3: the LMCache server's leader is recorded the same way before it
/// runs, so its leader alone, or beside the API process (a canonical set), is
/// a shape too. Field sizes are bounded by `encode` on the way in and by
/// `decode` on the way out.
pub(super) fn canonical_members_or_empty(
    ids: &[ProcessIdentity],
) -> Result<Vec<ProcessIdentity>, LifecycleError> {
    match ids {
        [] => Ok(Vec::new()),
        [only] if only.role != "api" && only.role != capyctl_domain::completion::LMCACHE_ROLE => {
            Err(LifecycleError::Invalid)
        }
        _ => canonical_members(ids),
    }
}

/// What the binding records as having been started, in the same normal form the
/// evidence is put into, so the two are compared as sets and not as orderings.
pub(super) fn recorded_identities(
    tx: &Transaction<'_>,
    binding_id: &str,
) -> Result<Vec<ProcessIdentity>, LifecycleError> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT identities_json FROM runtime_bindings WHERE id=?1",
            [binding_id],
            |r| r.get(0),
        )
        .optional()?;
    let dtos: Vec<IdentityDto> = decode(&raw.ok_or(LifecycleError::Conflict)?)?;
    canonical_members_or_empty(&identities(&dtos)).map_err(|_| LifecycleError::CorruptStoredData)
}

/// Spec §6: the freshness window of ordinary cleanup, without its `now <= deadline`
/// bound. A launch that failed by running out its own deadline can only be observed
/// gone after that deadline, so the bound is unsatisfiable here by construction; the
/// ttl still holds the observation to a bounded age.
fn fresh_after_deadline(
    issued: i64,
    observed: i64,
    now: i64,
    ttl: i64,
) -> Result<(), LifecycleError> {
    if issued < 0
        || ttl <= 0
        || observed < issued
        || now < observed
        || observed.checked_add(ttl).is_none_or(|end| now > end)
    {
        return Err(LifecycleError::Rejected("evidence freshness".into()));
    }
    Ok(())
}

impl crate::Store {
    /// Spec §6: release a launch that failed after arm, against proof that nothing
    /// it started remains. The step is cancelled, the run and the operation fail,
    /// and the binding, port lease, resource grant, claim and engine key are given
    /// up in the same transaction that records the evidence at a new completion
    /// epoch. The deployment's `desired_state` is not touched: what the owner asked
    /// for did not change because one launch failed.
    ///
    /// The guards are those of `complete_cleanup` with two deliberate differences.
    /// The step-deadline bound is dropped, for the reason `fresh_after_deadline`
    /// gives. And `complete_cleanup` refuses while the deployment holds a request
    /// lease under any other fence, where this releases its own fence's leases
    /// without that check: an Initialize never enables dispatch, so a lease under
    /// another fence is not evidence about this launch, and refusing on it would
    /// leave a failed launch retained over a fence it cannot affect.
    pub fn release_failed_launch(
        &self,
        s: &CoordinatorSession,
        id: &str,
        evidence: &CleanupEvidence,
        now: i64,
        ttl: i64,
    ) -> Result<(), LifecycleError> {
        self.release_failed_launch_coded(s, id, evidence, now, ttl, "launch_failed")
    }

    /// [`Self::release_failed_launch`] with the operation's closed failure
    /// code: ADR 0033 §9, a `lmcache: required` launch that failed for a
    /// launch-time reason fails `lmcache_unavailable:<reason>`; ADR 0035 §13,
    /// a launch on several GPUs fails `tp_rank_unobserved` or
    /// `engine_listener_exposed`; ADR 0038 §16, a TensorRT-LLM launch fails
    /// `kv_cache_short`, `engine_process_escaped` or
    /// `engine_listener_exposed`; ADR 0036 §6, an embeddings restart fails
    /// `wake_mismatch`; a compiler-observed deadline fails `kernel_build_timeout`.
    /// Any other code than these or `launch_failed` is refused.
    #[allow(clippy::too_many_arguments)]
    pub fn release_failed_launch_coded(
        &self,
        s: &CoordinatorSession,
        id: &str,
        evidence: &CleanupEvidence,
        now: i64,
        ttl: i64,
        error_code: &str,
    ) -> Result<(), LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        release_with_code(&tx, s, id, evidence, now, ttl, error_code)?;
        tx.commit()?;
        Ok(())
    }

    /// SPEC §6.3 / T10: settle an interrupted initialization as stopped,
    /// never failed. The same identity, freshness and gone-evidence guards
    /// apply as to a failed launch; intent alone never releases accounting.
    pub fn release_stopped_launch(
        &self,
        s: &CoordinatorSession,
        id: &str,
        evidence: &CleanupEvidence,
        now: i64,
        ttl: i64,
    ) -> Result<(), LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, s)?;
        release_with_code(&tx, s, id, evidence, now, ttl, "stopped")?;
        tx.commit()?;
        Ok(())
    }

    /// Spec §6: the ttl the release guard checks is the host's observation ttl on
    /// the step's own effective revision. A caller reads it here so that it offers
    /// the value the guard will compare against, rather than one derived elsewhere
    /// that the guard would then refuse.
    pub fn observation_ttl_for_step(&self, id: &str) -> Result<i64, LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let (_, e, _) = load(&tx, id)?;
        Ok(e.host.observation_ttl_ms)
    }

    /// The processes a binding has on record, which are exactly the ones a release
    /// must prove gone. A caller builds its evidence from this, so that the set it
    /// offers is the set the guard requires.
    pub fn runtime_binding_identities(
        &self,
        binding_id: &str,
    ) -> Result<Vec<ProcessIdentity>, LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        recorded_identities(&tx, binding_id)
    }
}

/// [`crate::Store::release_failed_launch_coded`] inside the caller's
/// transaction.
pub(super) fn release_with_code(
    tx: &Transaction<'_>,
    s: &CoordinatorSession,
    id: &str,
    evidence: &CleanupEvidence,
    now: i64,
    ttl: i64,
    error_code: &str,
) -> Result<(), LifecycleError> {
    let lmcache_code = error_code
        .strip_prefix("lmcache_unavailable:")
        .and_then(capyctl_config::lmcache::LmcacheOffReason::parse)
        .is_some();
    let local_tp_code = [
        capyctl_domain::local_tp::TP_RANK_UNOBSERVED,
        capyctl_domain::local_tp::ENGINE_LISTENER_EXPOSED,
    ]
    .contains(&error_code);
    let tensorrt_llm_code = [
        capyctl_config::tensorrt_llm::KV_CACHE_SHORT,
        capyctl_config::tensorrt_llm::ENGINE_PROCESS_ESCAPED,
    ]
    .contains(&error_code);
    let stopped = error_code == "stopped";
    // ADR 0036 §6: a mismatch still owes verified termination.
    if error_code != "launch_failed"
        && error_code != capyctl_domain::diagnostics::KERNEL_BUILD_TIMEOUT
        && !stopped
        && error_code != crate::wake_canary::WAKE_MISMATCH
        && !lmcache_code
        && !local_tp_code
        && !tensorrt_llm_code
    {
        return Err(LifecycleError::Invalid);
    }
    if !is_ordinary(tx, id)? {
        return Err(LifecycleError::Unsupported);
    }
    let supplied = evidence_value(id, evidence, stopped)?;
    // A replay is answered from the evidence alone, before the plan is loaded. The
    // release deletes the reservation and the claim the plan describes, so after it
    // the plan no longer reads back as live work; the recorded evidence is what
    // says the release already happened, and it says so exactly.
    if let Some(old) = recorded(tx, id)? {
        return if old == supplied {
            Ok(())
        } else {
            Err(LifecycleError::Conflict)
        };
    }
    let (p, e, state) = load(tx, id)?;
    // Admission may already have been closed by whatever noticed the failure, so
    // this is the current check without the admission requirement.
    current_admitted(tx, s, &p, false, false)?;
    if stopped {
        let intent: bool = tx.query_row(
            "SELECT (d.admin_stopped=1 OR i.operator_stopped=1) AND i.desired_state='stopped'
               FROM deployment_instances i JOIN deployments d ON d.id=i.deployment_id
              WHERE i.deployment_id=?1 AND i.instance_index=?2",
            params![p.deployment_id, p.instance_index],
            |r| r.get(0),
        )?;
        if !intent {
            return Err(LifecycleError::Conflict);
        }
    }
    if !matches!(state.as_str(), "armed" | "uncertain")
        || evidence.binding_id != p.binding_id
        || evidence.incarnation != p.incarnation
        || canonical_members_or_empty(&evidence.identities)?
            != recorded_identities(tx, &p.binding_id)?
    {
        return Err(LifecycleError::Conflict);
    }
    if ttl != e.host.observation_ttl_ms {
        return Err(LifecycleError::Invalid);
    }
    let execution = p.execution.as_ref().ok_or(LifecycleError::Conflict)?;
    fresh_after_deadline(execution.issued_at_ms, evidence.observed_at_ms, now, ttl)?;
    one(tx.execute(
        "UPDATE lifecycle_steps SET state='cancelled' WHERE id=?1 AND state IN ('armed','uncertain')",
        [id],
    )?)?;
    one(tx.execute(
        "UPDATE lifecycle_runs SET state=?2 WHERE operation_id=?1 AND state IN ('running','uncertain')",
        params![p.operation_id, if stopped { "succeeded" } else { "failed" }],
    )?)?;
    one(tx.execute(
        "UPDATE operations SET state=?2,error_code=?3 WHERE id=?1 AND state='running'",
        params![
            p.operation_id,
            if stopped { "succeeded" } else { "failed" },
            if stopped { None } else { Some(error_code) }
        ],
    )?)?;
    // ADR 0028 §11, SPEC §11: a failed group launch is released only once
    // every member settled on its own host's evidence; it holds no
    // instance-owner charge of its own.
    match crate::groups::plan_settled(tx, &p.deployment_id, p.instance_index, p.generation)? {
        Some(true) => {}
        Some(false) => return Err(LifecycleError::Conflict),
        None => one(tx.execute(
            "DELETE FROM resource_owners WHERE owner_id=?1",
            [&p.owner()],
        )?)?,
    }
    one(tx.execute(
        "DELETE FROM endpoint_leases WHERE binding_id=?1",
        [&p.binding_id],
    )?)?;
    one(tx.execute(
        "UPDATE runtime_bindings SET state='released' WHERE id=?1 AND state='uncertain'",
        [&p.binding_id],
    )?)?;
    // Spec §3: the encrypted engine key does not outlive the binding it was issued
    // for. A launch may fail before a key was ever stored, so this is not `one`.
    tx.execute(
        "DELETE FROM engine_secrets WHERE binding_id=?1",
        [&p.binding_id],
    )?;
    one(tx.execute(
        "DELETE FROM lifecycle_claims WHERE operation_id=?1",
        [&p.operation_id],
    )?)?;
    // An initialize never enables dispatch, so a lease on this fence would be one
    // nothing can hold any more. Dropping it keeps the fence clean for the next
    // attempt; there is ordinarily nothing to drop.
    tx.execute("DELETE FROM request_leases WHERE deployment_id=?1 AND revision=?2 AND generation=?3 AND session_id=?4",params![p.deployment_id,p.revision,p.generation,p.session_id])?;
    // The epoch advances because a grant was released, which is what it counts.
    let epoch = resource_ledger::advance_completion_epoch(tx)?;
    tx.execute(
        "INSERT INTO lifecycle_evidence(step_id,evidence_json,committed_epoch) VALUES(?1,?2,?3)",
        params![id, supplied, epoch],
    )?;
    if stopped {
        tx.execute(
            "UPDATE deployment_instances SET desired_state='stopped',admission_enabled=0,dispatch_enabled=0
              WHERE deployment_id=?1 AND instance_index=?2 AND generation=?3",
            params![p.deployment_id, p.instance_index, p.generation],
        )?;
    }
    event(
        tx,
        s,
        &p,
        if stopped {
            Transition::LaunchStopped
        } else {
            Transition::LaunchFailed
        },
        Some(epoch),
    )
}

/// Evidence already recorded against this step, if the release ran before. What it
/// released is checked here too, so a replay confirms a finished release rather
/// than merely a matching record.
fn recorded(tx: &Transaction<'_>, id: &str) -> Result<Option<String>, LifecycleError> {
    let prior: Option<String> = tx
        .query_row(
            "SELECT evidence_json FROM lifecycle_evidence WHERE step_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = prior else {
        return Ok(None);
    };
    let Ok(gone) = decode::<Gone>(&raw) else {
        // Some other kind of evidence stands against this step. This release did
        // not write it and must not claim it as its own replay; returning it as it
        // stands refuses the call, because it cannot equal a release encoding.
        return Ok(Some(raw));
    };
    let released:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM lifecycle_steps WHERE id=?1 AND state='cancelled') AND EXISTS(SELECT 1 FROM runtime_bindings WHERE id=?2 AND state='released') AND NOT EXISTS(SELECT 1 FROM endpoint_leases WHERE binding_id=?2) AND NOT EXISTS(SELECT 1 FROM engine_secrets WHERE binding_id=?2)",params![id,gone.binding_id],|r|r.get(0))?;
    if gone.version != 1 || gone.step_id != id || !released {
        return Err(LifecycleError::CorruptStoredData);
    }
    nonempty_receipt(&gone.receipt)?;
    Ok(Some(raw))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{armed_ordinary, identity};
    use super::*;
    use crate::secrets::{new_engine_key, SecretRole, SecretsKey};

    fn text(store: &crate::Store, sql: &str, id: &str) -> String {
        store.conn.query_row(sql, [id], |r| r.get(0)).unwrap()
    }
    fn count(store: &crate::Store, sql: &str, id: &str) -> i64 {
        store.conn.query_row(sql, [id], |r| r.get(0)).unwrap()
    }
    fn step_state(store: &crate::Store, id: &str) -> String {
        text(store, "SELECT state FROM lifecycle_steps WHERE id=?1", id)
    }
    fn run_state(store: &crate::Store, operation: &str) -> String {
        text(
            store,
            "SELECT state FROM lifecycle_runs WHERE operation_id=?1",
            operation,
        )
    }
    fn binding_state(store: &crate::Store, id: &str) -> String {
        text(store, "SELECT state FROM runtime_bindings WHERE id=?1", id)
    }
    fn desired_state(store: &crate::Store, id: &str) -> String {
        text(
            store,
            "SELECT desired_state FROM deployments WHERE id=?1",
            id,
        )
    }

    // T10 T20: accepted intent and a stale empty read do not prove the
    // recorded process exited. Only exact fresh gone evidence releases it.
    #[test]
    fn stopped_loading_launch_retains_accounting_until_exact_exit_evidence() {
        let (store, session, fence, execution) = armed_ordinary();
        let now = execution.issued_at_ms + 10;
        let api = identity("api", 7);
        store
            .record_launch_identity(&session, &fence, &execution.binding_id, &api)
            .unwrap();
        let epoch = store.resource_snapshot().unwrap().epoch;
        store
            .accept_administrative_stop_command(
                &session,
                "owner",
                &fence.deployment_id,
                fence.revision,
                "stop-loading",
                now,
                now + 1000,
            )
            .unwrap();
        let ttl = store
            .observation_ttl_for_step(&execution.token.step_id)
            .unwrap();
        let mut evidence = CleanupEvidence {
            binding_id: execution.binding_id.clone(),
            incarnation: execution.incarnation.clone(),
            identities: Vec::new(),
            observed_at_ms: now,
            receipt: "verified process group exit".into(),
        };
        assert!(store
            .release_stopped_launch(&session, &execution.token.step_id, &evidence, now, ttl)
            .is_err());
        assert_eq!(store.resource_snapshot().unwrap().epoch, epoch);
        assert_eq!(binding_state(&store, &execution.binding_id), "uncertain");
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM resource_owners WHERE deployment_id=?1",
                &fence.deployment_id
            ),
            1
        );
        evidence.identities.push(api);
        store
            .release_stopped_launch(&session, &execution.token.step_id, &evidence, now, ttl)
            .unwrap();
        assert_eq!(store.resource_snapshot().unwrap().epoch, epoch + 1);
        assert_eq!(binding_state(&store, &execution.binding_id), "released");
        assert_eq!(
            run_state(&store, &execution.token.operation_id),
            "succeeded"
        );
        assert_eq!(desired_state(&store, &fence.deployment_id), "stopped");
        assert_eq!(
            store
                .initialize_status(&session, &execution.token.step_id, now)
                .unwrap(),
            worker::InitializeStatus::Closed
        );
    }

    // T30/T34: an explicit retry is legal only after verified failed-launch cleanup.
    #[test]
    fn start_after_verified_failure_creates_a_fresh_operation() {
        for code in [
            "launch_failed",
            capyctl_domain::diagnostics::KERNEL_BUILD_TIMEOUT,
        ] {
            let (store, session, fence, execution) = armed_ordinary();
            let now = execution.issued_at_ms + 10;
            let evidence = CleanupEvidence {
                binding_id: execution.binding_id.clone(),
                incarnation: execution.incarnation.clone(),
                identities: vec![],
                observed_at_ms: now,
                receipt: "no process was associated".into(),
            };
            let ttl = store
                .observation_ttl_for_step(&execution.token.step_id)
                .unwrap();
            store
                .release_failed_launch_coded(
                    &session,
                    &execution.token.step_id,
                    &evidence,
                    now,
                    ttl,
                    code,
                )
                .unwrap();
            assert_eq!(
                text(
                    &store,
                    "SELECT error_code FROM operations WHERE id=?1",
                    &execution.token.operation_id,
                ),
                code
            );
            store
                .set_admission_enabled(&fence.deployment_id, false)
                .unwrap();
            let retry = store
                .accept_start(&session, &fence, now + 1, now + 1000)
                .unwrap();
            assert!(!retry.joined);
            assert_ne!(retry.operation_id, execution.token.operation_id);
            assert_ne!(retry.binding_id, execution.binding_id);
        }
    }

    /// #226 (SPEC §13.3 / T21): a launch released after it failed before
    /// readiness is still named for its generation, with the host its ingress
    /// was frozen to, so its engine log can be read there; a retained launch
    /// is not released, and another generation never names it. A retry's
    /// reserved launch leaves the released one named.
    // T21
    #[test]
    fn a_released_failed_launch_is_named_for_its_generation() {
        let (store, session, fence, execution) = armed_ordinary();
        let released = |generation| {
            store
                .released_launch_at(&fence.deployment_id, 0, generation)
                .unwrap()
        };
        assert_eq!(released(fence.generation), None, "still retained");
        // SPEC §§6, 15: a remote launch's ingress (its host) is frozen with
        // its binding before it is sent.
        store
            .conn
            .execute_batch(&format!(
                "INSERT OR IGNORE INTO enrolled_hosts(host_id,host_name,key_digest) VALUES('lab','lab','digest');
                 INSERT INTO remote_binding_ingress VALUES('{}','lab','http://100.64.0.1:9443');",
                execution.binding_id
            ))
            .unwrap();
        let now = execution.issued_at_ms + 10;
        let evidence = CleanupEvidence {
            binding_id: execution.binding_id.clone(),
            incarnation: execution.incarnation.clone(),
            identities: vec![],
            observed_at_ms: now,
            receipt: "no process was associated".into(),
        };
        let ttl = store
            .observation_ttl_for_step(&execution.token.step_id)
            .unwrap();
        store
            .release_failed_launch(&session, &execution.token.step_id, &evidence, now, ttl)
            .unwrap();
        let named = Some(crate::serving::ReleasedLaunch {
            revision: fence.revision,
            incarnation: execution.incarnation.clone(),
            remote_host: Some("lab".into()),
        });
        assert_eq!(released(fence.generation), named);
        assert_eq!(released(fence.generation + 1), None);
        store
            .set_admission_enabled(&fence.deployment_id, false)
            .unwrap();
        store
            .accept_start(&session, &fence, now + 1, now + 1000)
            .unwrap();
        assert_eq!(released(fence.generation), named);
    }

    /// Spec §6: a launch that failed after arm is released with gone evidence. The
    /// step is cancelled, the run and the operation fail, the binding, lease, grant
    /// and claim are released, the engine key row is deleted, and the deployment
    /// keeps the ready state its owner asked for.
    // T30
    // T34
    #[test]
    fn a_failed_launch_is_released_with_evidence() {
        let (mut store, session, fence, execution) = armed_ordinary();
        store.set_secrets_key(SecretsKey::generate_ephemeral());
        let api = identity("api", 7);
        store
            .record_launch_identity(&session, &fence, &execution.binding_id, &api)
            .unwrap();
        store
            .store_engine_key(
                &execution.binding_id,
                &execution.incarnation,
                &new_engine_key(),
                SecretRole::Inference,
            )
            .unwrap();
        let step = execution.token.step_id.clone();
        let operation = execution.token.operation_id.clone();
        let ttl = store.observation_ttl_for_step(&step).unwrap();
        assert_eq!(
            store
                .runtime_binding_identities(&execution.binding_id)
                .unwrap(),
            vec![api.clone()],
            "the binding records the API process the launcher wrote"
        );
        let before = store.resource_snapshot().unwrap().epoch;
        let now = execution.issued_at_ms + 10;
        let evidence = CleanupEvidence {
            binding_id: execution.binding_id.clone(),
            incarnation: execution.incarnation.clone(),
            identities: vec![api],
            observed_at_ms: now,
            receipt: "every recorded process observed gone".into(),
        };
        store
            .release_failed_launch(&session, &step, &evidence, now, ttl)
            .unwrap();

        assert_eq!(step_state(&store, &step), "cancelled");
        assert_eq!(run_state(&store, &operation), "failed");
        assert_eq!(
            text(
                &store,
                "SELECT state FROM operations WHERE id=?1",
                &operation
            ),
            "failed"
        );
        assert_eq!(
            text(
                &store,
                "SELECT error_code FROM operations WHERE id=?1",
                &operation
            ),
            "launch_failed"
        );
        assert_eq!(binding_state(&store, &execution.binding_id), "released");
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM endpoint_leases WHERE binding_id=?1",
                &execution.binding_id
            ),
            0
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM resource_owners WHERE owner_id=?1",
                &fence.deployment_id
            ),
            0
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM engine_secrets WHERE binding_id=?1",
                &execution.binding_id
            ),
            0
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM lifecycle_claims WHERE operation_id=?1",
                &operation
            ),
            0
        );
        assert_eq!(
            desired_state(&store, &fence.deployment_id),
            "ready",
            "a failed launch does not change what the owner asked for"
        );
        assert!(
            store.resource_snapshot().unwrap().epoch > before,
            "releasing a grant advances the completion epoch"
        );
        assert_eq!(
            count(
                &store,
                "SELECT COUNT(*) FROM lifecycle_evidence WHERE step_id=?1",
                &step
            ),
            1
        );

        store
            .release_failed_launch(&session, &step, &evidence, now + 1, ttl)
            .unwrap();
        let other = CleanupEvidence {
            receipt: "different".into(),
            ..evidence.clone()
        };
        assert!(matches!(
            store.release_failed_launch(&session, &step, &other, now + 1, ttl),
            Err(LifecycleError::Conflict)
        ));
    }

    /// Spec §6 step 1: when no identity was ever recorded, that is itself the
    /// evidence, and the identity set offered must be empty in the same way.
    // T30
    #[test]
    fn a_never_released_launch_is_released_with_an_empty_identity_set() {
        let (store, session, fence, execution) = armed_ordinary();
        let step = execution.token.step_id.clone();
        let ttl = store.observation_ttl_for_step(&step).unwrap();
        assert!(store
            .runtime_binding_identities(&execution.binding_id)
            .unwrap()
            .is_empty());
        let now = execution.issued_at_ms + 10;
        let evidence = CleanupEvidence {
            binding_id: execution.binding_id.clone(),
            incarnation: execution.incarnation.clone(),
            identities: vec![],
            observed_at_ms: now,
            receipt: "gate never opened; child disposed".into(),
        };
        store
            .release_failed_launch(&session, &step, &evidence, now, ttl)
            .unwrap();
        assert_eq!(step_state(&store, &step), "cancelled");
        assert_eq!(binding_state(&store, &execution.binding_id), "released");
        assert_eq!(desired_state(&store, &fence.deployment_id), "ready");
    }

    /// Spec §6: an empty recorded set is matched only by an empty evidence set. A
    /// release that names a process the binding never recorded proves nothing.
    // T32
    #[test]
    fn evidence_naming_an_unrecorded_process_is_refused() {
        let (store, session, _, execution) = armed_ordinary();
        let step = execution.token.step_id.clone();
        let ttl = store.observation_ttl_for_step(&step).unwrap();
        let now = execution.issued_at_ms + 10;
        let evidence = CleanupEvidence {
            binding_id: execution.binding_id.clone(),
            incarnation: execution.incarnation.clone(),
            identities: vec![identity("api", 7)],
            observed_at_ms: now,
            receipt: "observed gone".into(),
        };
        assert!(matches!(
            store.release_failed_launch(&session, &step, &evidence, now, ttl),
            Err(LifecycleError::Conflict)
        ));
        assert_eq!(step_state(&store, &step), "armed");
    }

    /// Spec §6: the evidence's identity set must equal what was recorded.
    // T32
    #[test]
    fn mismatched_identities_are_refused() {
        let (store, session, fence, execution) = armed_ordinary();
        store
            .record_launch_identity(&session, &fence, &execution.binding_id, &identity("api", 7))
            .unwrap();
        let step = execution.token.step_id.clone();
        let ttl = store.observation_ttl_for_step(&step).unwrap();
        let now = execution.issued_at_ms + 10;
        let evidence = CleanupEvidence {
            binding_id: execution.binding_id.clone(),
            incarnation: execution.incarnation.clone(),
            identities: vec![identity("api", 8)],
            observed_at_ms: now,
            receipt: "observed gone".into(),
        };
        assert!(matches!(
            store.release_failed_launch(&session, &step, &evidence, now, ttl),
            Err(LifecycleError::Conflict)
        ));
        assert_eq!(step_state(&store, &step), "armed");
        assert_eq!(binding_state(&store, &execution.binding_id), "uncertain");
    }

    /// Spec §6: a deadline-triggered failure can only be observed gone after that
    /// deadline, so evidence past it is accepted while the ttl still holds the
    /// observation to a bounded age.
    // T32
    #[test]
    fn evidence_after_the_step_deadline_is_accepted_when_fresh() {
        let (store, session, _, execution) = armed_ordinary();
        let step = execution.token.step_id.clone();
        let ttl = store.observation_ttl_for_step(&step).unwrap();
        let now = execution.deadline_ms + 5_000;
        let stale = CleanupEvidence {
            binding_id: execution.binding_id.clone(),
            incarnation: execution.incarnation.clone(),
            identities: vec![],
            observed_at_ms: now - ttl - 1,
            receipt: "observed gone, too long ago".into(),
        };
        assert!(
            matches!(
                store.release_failed_launch(&session, &step, &stale, now, ttl),
                Err(LifecycleError::Rejected(_))
            ),
            "the ttl still bounds the age of the observation"
        );
        let fresh = CleanupEvidence {
            observed_at_ms: now - 100,
            receipt: "observed gone after the deadline".into(),
            ..stale.clone()
        };
        store
            .release_failed_launch(&session, &step, &fresh, now, ttl)
            .unwrap();
        assert_eq!(step_state(&store, &step), "cancelled");
    }

    /// The ttl a caller offers must be the one the host's policy sets, so that a
    /// looser window cannot be smuggled in with the evidence.
    // T32
    #[test]
    fn a_ttl_that_is_not_the_hosts_is_refused() {
        let (store, session, _, execution) = armed_ordinary();
        let step = execution.token.step_id.clone();
        let ttl = store.observation_ttl_for_step(&step).unwrap();
        let now = execution.issued_at_ms + 10;
        let evidence = CleanupEvidence {
            binding_id: execution.binding_id.clone(),
            incarnation: execution.incarnation.clone(),
            identities: vec![],
            observed_at_ms: now,
            receipt: "observed gone".into(),
        };
        assert!(matches!(
            store.release_failed_launch(&session, &step, &evidence, now, ttl + 1),
            Err(LifecycleError::Invalid)
        ));
    }

    /// ADR 0038 §16: a TensorRT-LLM launch stopped at readiness fails with
    /// its closed code (`kv_cache_short`, `engine_process_escaped`, or
    /// `engine_listener_exposed` on one GPU), recorded on its operation; a
    /// code outside the closed set is refused and nothing is released.
    // T49
    #[test]
    fn a_tensorrt_llm_launch_failure_keeps_its_closed_code() {
        for code in [
            "kv_cache_short",
            "engine_process_escaped",
            "engine_listener_exposed",
        ] {
            let (store, session, _, execution) = armed_ordinary();
            let step = execution.token.step_id.clone();
            let ttl = store.observation_ttl_for_step(&step).unwrap();
            let now = execution.issued_at_ms + 10;
            let evidence = CleanupEvidence {
                binding_id: execution.binding_id.clone(),
                incarnation: execution.incarnation.clone(),
                identities: vec![],
                observed_at_ms: now,
                receipt: "observed gone".into(),
            };
            assert!(matches!(
                store.release_failed_launch_coded(
                    &session,
                    &step,
                    &evidence,
                    now,
                    ttl,
                    "kv_geometry_unsupported"
                ),
                Err(LifecycleError::Invalid)
            ));
            assert_eq!(step_state(&store, &step), "armed");
            store
                .release_failed_launch_coded(&session, &step, &evidence, now, ttl, code)
                .unwrap();
            assert_eq!(step_state(&store, &step), "cancelled", "{code}");
            assert_eq!(
                text(
                    &store,
                    "SELECT error_code FROM operations WHERE id=(SELECT operation_id FROM \
                     lifecycle_steps WHERE id=?1)",
                    &step
                ),
                code
            );
        }
    }
}
