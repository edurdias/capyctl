//! Deadline-only release of an exact ordinary Initialize reservation that never armed.
use super::*;

pub(super) const ERROR_CODE: &str = "deadline_expired_unarmed";

fn no_effects(tx: &Transaction<'_>, p: &Plan) -> Result<(), LifecycleError> {
    no_effects_with_successor(tx, p, None, None, true, false)
}

// Only the closed unarmed Stop validator may admit its separately validated
// successor. Historical reads ignore a replacement's current ownership.
/// `successor_generation` is the generation the successor's fence moved the
/// instance to (ADR 0013 §5: drawn from the deployment's counter, so not
/// necessarily the next integer); without one it is taken as the next.
///
/// When `allow_undispatched_group_owners` is true (unarmed Stop acceptance and
/// non-terminal reads while a group Initialize is still in `Prepare`), member
/// owners and grants of an exact undispatched group plan (`dispatched = 0` for
/// every member of this generation) are permitted; any dispatched member, any
/// non-member owner, or any unsettled plan from another generation is refused.
/// Terminal reads and expiry pass `false`, requiring the group plan to be
/// settled with zero remaining owners and worker leases.
fn verify_group_grants_ownership(
    tx: &Transaction<'_>,
    p: &Plan,
    allow_undispatched_group_owners: bool,
) -> Result<(), LifecycleError> {
    let plan_state: Option<String> = tx
        .query_row(
            "SELECT state FROM group_plans
              WHERE deployment_id=?1 AND instance_index=?2 AND generation=?3",
            params![p.deployment_id, p.instance_index, p.generation],
            |r| r.get(0),
        )
        .optional()?;
    let (member_count, dispatched_count): (i64, i64) = tx.query_row(
        "SELECT COUNT(*), COALESCE(SUM(CASE WHEN dispatched!=0 THEN 1 ELSE 0 END), 0)
           FROM group_members
          WHERE deployment_id=?1 AND instance_index=?2 AND generation=?3",
        params![p.deployment_id, p.instance_index, p.generation],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if dispatched_count != 0 {
        return Err(LifecycleError::Conflict);
    }
    if plan_state.is_some() && member_count < 2 {
        return Err(LifecycleError::Conflict);
    }
    if plan_state.as_deref() == Some("active") && !allow_undispatched_group_owners {
        return Err(LifecycleError::Conflict);
    }

    type GrantIdentity = (String, String, i64, i64, u64, String);
    let mut stmt = tx.prepare(
        "SELECT deployment_id, operation_id, request_json
           FROM resource_grants
          WHERE operation_id=?1 OR deployment_id=?2",
    )?;
    let rows = stmt.query_map(params![p.operation_id, p.deployment_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let mut predecessor_gen_grants: i64 = 0;
    for row in rows {
        let (grant_dep, grant_op, request_json) = row?;
        let parsed = serde_json::from_str::<GrantIdentity>(&request_json).ok();
        if grant_op == p.operation_id {
            let Some((dep, op, rev, gen, _, _)) = parsed else {
                return Err(LifecycleError::Conflict);
            };
            if grant_dep != p.deployment_id
                || dep != p.deployment_id
                || op != p.operation_id
                || rev != p.revision
                || gen != p.generation
            {
                return Err(LifecycleError::Conflict);
            }
            predecessor_gen_grants += 1;
        } else if grant_dep == p.deployment_id {
            // Another operation may hold historical grants for earlier
            // generations, never for this plan's generation.
            match parsed {
                Some((dep, _, _, gen, _, _)) if dep == p.deployment_id && gen == p.generation => {
                    return Err(LifecycleError::Conflict);
                }
                None if plan_state.is_some() => {
                    return Err(LifecycleError::Conflict);
                }
                _ => {}
            }
        }
    }

    match plan_state.as_deref() {
        Some("active" | "settled") => {
            // Prove that the predecessor operation itself supplied grants for
            // every member of this plan (and, from the loop above, that no
            // other operation holds any grant for this generation).
            if predecessor_gen_grants < member_count {
                return Err(LifecycleError::Conflict);
            }
        }
        None => {
            if predecessor_gen_grants != 0 {
                return Err(LifecycleError::Conflict);
            }
        }
        Some(_) => return Err(LifecycleError::Conflict),
    }
    Ok(())
}

pub(super) fn no_effects_with_successor(
    tx: &Transaction<'_>,
    p: &Plan,
    successor: Option<(&str, &str)>,
    successor_generation: Option<i64>,
    current: bool,
    allow_undispatched_group_owners: bool,
) -> Result<(), LifecycleError> {
    if p.execution.is_some() {
        return Err(LifecycleError::Conflict);
    }
    verify_group_grants_ownership(tx, p, allow_undispatched_group_owners)?;
    let clean: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_bindings WHERE id=?1 AND identities_json='[]')
         AND NOT EXISTS(SELECT 1 FROM owned_launch_associations WHERE step_id=?2 OR binding_id=?1 OR incarnation=?3)
         AND NOT EXISTS(SELECT 1 FROM lifecycle_evidence WHERE step_id IN (SELECT id FROM lifecycle_steps WHERE id=?2 OR binding_id=?1))
         AND NOT EXISTS(SELECT 1 FROM lifecycle_steps WHERE (id=?2 OR binding_id=?1) AND (state IN ('armed','uncertain') OR (state='completed' AND id IS NOT ?6) OR grant_id IS NOT NULL))
         AND NOT EXISTS(SELECT 1 FROM group_members m WHERE m.deployment_id=?5 AND m.instance_index=?11 AND m.generation=?10 AND m.dispatched!=0)
         AND NOT EXISTS(SELECT 1 FROM resource_grants WHERE operation_id=?7)
         AND (
             (?13=1
               AND NOT EXISTS(SELECT 1 FROM group_plans gp WHERE gp.deployment_id=?5 AND gp.instance_index=?11 AND gp.generation!=?10 AND gp.state!='settled')
               AND NOT EXISTS(SELECT 1 FROM resource_owners o WHERE o.deployment_id=?5 AND o.instance_index=?11
                 AND (o.member_rank IS NULL OR NOT EXISTS(SELECT 1 FROM group_members m WHERE m.deployment_id=?5 AND m.instance_index=?11 AND m.generation=?10 AND m.owner_id=o.owner_id AND m.dispatched=0))))
             OR (?13=0
               AND NOT EXISTS(SELECT 1 FROM group_plans gp WHERE gp.deployment_id=?5 AND gp.instance_index=?11 AND gp.generation=?10 AND gp.state!='settled')
               AND (
                 (?8=0 AND EXISTS(SELECT 1 FROM deployment_instances i WHERE i.deployment_id=?5 AND i.instance_index=?11 AND (i.revision>?9 OR i.generation>COALESCE(?12,?10+1))))
                 OR (
                   NOT EXISTS(SELECT 1 FROM resource_owners WHERE deployment_id=?5 AND instance_index=?11)
                   AND NOT EXISTS(SELECT 1 FROM endpoint_leases l WHERE l.group_owner IN (SELECT m.owner_id FROM group_members m WHERE m.deployment_id=?5 AND m.instance_index=?11 AND m.generation=?10))
                 )
               ))
         )
         AND NOT EXISTS(SELECT 1 FROM request_leases WHERE deployment_id=?5 AND instance_index=?11 AND (?8 OR (revision<=?9 AND generation<=COALESCE(?12,?10+1))))
         AND NOT EXISTS(SELECT 1 FROM lifecycle_steps WHERE binding_id=?1 AND id!=?2 AND id IS NOT ?6)",
        params![
            p.binding_id,
            p.step_id,
            p.incarnation,
            p.operation_id,
            p.deployment_id,
            successor.map(|s| s.0),
            successor.map(|s| s.1),
            current,
            p.revision,
            p.generation,
            p.instance_index,
            successor_generation,
            allow_undispatched_group_owners,
        ],
        |r| r.get(0),
    )?;
    if !clean {
        return Err(LifecycleError::Conflict);
    }
    Ok(())
}

pub(super) fn terminal(
    tx: &Transaction<'_>,
    session: &CoordinatorSession,
    p: &Plan,
    effective: &EffectiveDeployment,
    now: i64,
) -> Result<(), LifecycleError> {
    if p.session_id != session.id() || now < p.deadline_ms {
        return Err(LifecycleError::Stale);
    }
    validate_local(tx, p, effective, "cancelled")?;
    no_effects(tx, p)?;
    let exact: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM instance_runtime WHERE id=?1 AND revision=?2 AND current_generation=?3 AND kind='model' AND desired_state='stopped' AND observed_state='stopped' AND suspended=0 AND admission_enabled=0 AND dispatch_enabled=0)
         AND NOT EXISTS(SELECT 1 FROM lifecycle_claims WHERE (deployment_id=?1 AND instance_index=?5) OR operation_id=?4)",
        params![p.deployment_id,p.revision,p.generation,p.operation_id,p.instance_index],|r|r.get(0),
    )?;
    if !exact {
        return Err(LifecycleError::Stale);
    }
    Ok(())
}

impl crate::Store {
    /// Fail only a current, expired, unarmed ordinary Initialize. This is not
    /// cleanup authority: any evidence of an arm or effects denies release.
    /// Exact terminal retries are read-only and require the same current fence.
    pub fn expire_unarmed_initialize(
        &self,
        session: &CoordinatorSession,
        step_id: &str,
        now_ms: i64,
    ) -> Result<bool, LifecycleError> {
        if ulid::Ulid::from_string(step_id).is_err() || now_ms < 0 {
            return Err(LifecycleError::Invalid);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        check_session(&tx, session)?;
        let (p, e, state) = load(&tx, step_id)?;
        let changed = expire_in_transaction(&tx, session, &p, &e, &state, now_ms)?;
        tx.commit()?;
        Ok(changed)
    }
}

pub(super) fn expire_in_transaction(
    tx: &Transaction<'_>,
    session: &CoordinatorSession,
    p: &Plan,
    e: &EffectiveDeployment,
    state: &str,
    now_ms: i64,
) -> Result<bool, LifecycleError> {
    if state == "cancelled" {
        terminal(tx, session, p, e, now_ms)?;
        return Ok(false);
    }
    // ADR 0011 decision 4: a deployment that fails closes its own admission. Its
    // planned step still has to reach this deadline, so the release does not ask
    // whether the deployment is still admitting. Every other condition is
    // unchanged, and `no_effects` below still proves nothing was executed.
    current_admitted(tx, session, p, false, false)?;
    if state != "planned" || now_ms < p.deadline_ms {
        return Err(LifecycleError::Conflict);
    }
    no_effects(tx, p)?;
    let stopped: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM deployment_instances WHERE deployment_id=?1 AND instance_index=?2 AND observed_state='stopped' AND dispatch_enabled=0)",params![p.deployment_id,p.instance_index],|r|r.get(0))?;
    if !stopped {
        return Err(LifecycleError::Conflict);
    }
    one(tx.execute("UPDATE lifecycle_steps SET state='cancelled' WHERE id=?1 AND state='planned' AND session_id=?2 AND grant_id IS NULL",params![p.step_id,session.id()])?)?;
    one(tx.execute("UPDATE lifecycle_runs SET state='failed' WHERE operation_id=?1 AND session_id=?2 AND state='queued'",params![p.operation_id,session.id()])?)?;
    one(tx.execute("UPDATE operations SET state='failed',error_code=?2 WHERE id=?1 AND state='pending' AND error_code IS NULL",params![p.operation_id,ERROR_CODE])?)?;
    one(tx.execute("UPDATE deployment_instances SET desired_state='stopped',observed_state='stopped',admission_enabled=0,dispatch_enabled=0 WHERE deployment_id=?1 AND revision=?2 AND generation=?3",params![p.deployment_id,p.revision,p.generation])?)?;
    one(tx.execute("UPDATE runtime_bindings SET state='released' WHERE id=?1 AND incarnation=?2 AND state='reserved'",params![p.binding_id,p.incarnation])?)?;
    // Spec §3: the key row is deleted in the same transaction that releases the
    // binding, so the stored secret set is exactly the set of engines that exist.
    // The coordinator seals the key before it arms the step, so a start that
    // expires while still planned has one; a launch that never stored a key has
    // none, which is why this is not `one`.
    tx.execute(
        "DELETE FROM engine_secrets WHERE binding_id=?1",
        [&p.binding_id],
    )?;
    let binding: BindingDto = decode(&p.binding_json)?;
    let endpoint: std::net::SocketAddr = binding
        .endpoint
        .parse()
        .map_err(|_| LifecycleError::CorruptStoredData)?;
    one(tx.execute(
        "DELETE FROM endpoint_leases WHERE binding_id=?1 AND host='127.0.0.1' AND port=?2",
        params![p.binding_id, endpoint.port()],
    )?)?;
    one(tx.execute("DELETE FROM lifecycle_claims WHERE deployment_id=?1 AND operation_id=?2 AND revision=?3 AND generation=?4",params![p.deployment_id,p.operation_id,p.revision,p.generation])?)?;
    event(tx, session, p, Transition::ExpiredUnarmed, None)?;
    Ok(true)
}
