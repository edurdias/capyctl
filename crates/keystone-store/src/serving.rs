//! ADR 0013 §10 (unit I3): the router's read of a deployment's serving
//! instances.
//!
//! A deployment with several instances has one retained binding per instance
//! (ADR 0013 §5). The router balances across them, so it needs every instance
//! that holds a runtime together with the facts its choice depends on: the
//! instance's generation (which fences its request lease and names its load
//! samples), the host whose ingress serves it, the launch command the host
//! reports load under, and whether its dispatch gate is open. The gate here is
//! only a hint for ranking: the lease grant re-checks it in its own transaction
//! (SPEC §10, T18), and the forwarder is resolved for exactly the generation the
//! lease names.

use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};

use crate::lifecycle::{LifecycleError, StoredRuntimeBinding};

/// SPEC §17: the most instances one read returns. The configuration bound is
/// 64 instances per deployment (`keystone_config::instances::MAX_INSTANCES`).
pub const MAX_SERVING_INSTANCES: usize = 64;

/// #226: a released launch of an instance, as [`crate::Store::released_launch_at`]
/// names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleasedLaunch {
    pub revision: i64,
    pub incarnation: String,
    /// SPEC §§6, 15: the enrolled host its ingress was frozen to before the
    /// launch was sent; `None` for a launch on the controller's own machine.
    pub remote_host: Option<String>,
}

/// One instance of a deployment that holds a retained runtime binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServingInstanceRow {
    pub instance_index: u32,
    /// ADR 0013 §5: one generation per instance activation, drawn from the
    /// deployment's counter, so it identifies this incarnation alone.
    pub generation: i64,
    pub revision: i64,
    pub binding_id: String,
    pub incarnation: String,
    /// The instance's placed host (`None` before placement is recorded).
    pub host_id: Option<String>,
    /// The enrolled host whose private ingress serves this binding; `None` for
    /// an engine the embedded (standalone) role runs itself.
    pub remote_host: Option<String>,
    /// The completed Initialize step that launched this binding. A host reports
    /// the engine's load under it (`LoadView::owned_handle`).
    pub launch_command_id: Option<String>,
    /// Ready, admission and dispatch open, and the deployment not suspended.
    pub dispatch_open: bool,
    /// SPEC §13.2 (W13): an owned process of this binding's launch exited;
    /// its dispatch is closed until cleanup settles it.
    pub engine_exited: bool,
    /// ADR 0028 §9, §11: this incarnation is a multi-node group, served at
    /// its head's ingress (the router watches its requests' first token).
    pub group: bool,
    /// ADR 0035 §§2, 7: the number of GPUs of its host this incarnation
    /// runs on (its placed device list); 1 on one GPU and for a group. Above
    /// 1, the router watches each request's first token (ADR 0028 §11's
    /// stall rule) as for a group.
    pub local_tensor_parallel: u32,
}

/// ADR 0032 §1, §2: what decides whether a retained binding's lane carries
/// Keystone's request ID as SGLang's `rid` and can abort it: the engine family
/// and registered build its instance's revision froze as resolved on its
/// placed host (and GPU), the frozen tokenizer worker count, and the host
/// whose ingress serves it. The build is the profile's `build_fingerprint`
/// (the registered engine version), never the adapter's descriptor contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneEngine {
    pub engine: Option<String>,
    pub build_fingerprint: Option<String>,
    /// SGLang's `tokenizer_workers`; `None` for any other engine.
    pub tokenizer_workers: Option<u32>,
    /// The enrolled host whose ingress serves the binding; `None` for an
    /// engine the embedded role runs itself.
    pub remote_host: Option<String>,
    /// ADR 0037 §7: the launch's engine tracing decision was on.
    pub engine_trace: bool,
    /// SPEC §10: the launch proved `cache_salt` prefix-cache partitioning
    /// during readiness (e.g. llama-server reporting `"cache_salt": true`).
    pub cache_salt_supported: bool,
}

/// The gate a dispatch needs, over `deployment_instances i` and `deployments d`.
/// The same predicate `dispatch::grant_in` refuses a lease on.
const OPEN: &str = "(i.observed_state='ready' AND i.admission_enabled=1 AND i.dispatch_enabled=1 AND d.suspended=0)";

impl crate::Store {
    /// Every instance of `deployment_id` that holds a retained binding, by
    /// index, at most [`MAX_SERVING_INSTANCES`].
    pub fn serving_instances(
        &self,
        deployment_id: &str,
    ) -> Result<Vec<ServingInstanceRow>, LifecycleError> {
        // SPEC §17: read on every request; prepared once (`prepare_cached`).
        static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            format!(
                "SELECT i.instance_index,i.generation,i.revision,b.id,b.incarnation,i.host_id,r.host_id,
                    (SELECT s.id FROM lifecycle_steps s JOIN operations o ON o.id=s.operation_id
                      WHERE s.binding_id=b.id AND o.kind='initialize' AND s.state='completed'
                      ORDER BY s.id DESC LIMIT 1),
                    {OPEN},
                    EXISTS(SELECT 1 FROM lifecycle_steps x JOIN operations o ON o.id=x.operation_id
                            JOIN journal_entries j ON j.operation_id=o.id
                      WHERE x.binding_id=b.id AND o.kind='initialize' AND j.state='engine_exited'),
                    EXISTS(SELECT 1 FROM group_plans g WHERE g.deployment_id=i.deployment_id
                      AND g.instance_index=i.instance_index AND g.generation=i.generation),
                    COALESCE(json_array_length(i.device_json),0)
               FROM deployment_instances i
               JOIN deployments d ON d.id=i.deployment_id
               JOIN runtime_bindings b ON b.deployment_id=i.deployment_id
                    AND b.instance_index=i.instance_index AND b.state!='released'
               LEFT JOIN remote_binding_ingress r ON r.binding_id=b.id
              WHERE i.deployment_id=?1 AND i.generation IS NOT NULL AND i.revision IS NOT NULL
              ORDER BY i.instance_index LIMIT ?2"
            )
        });
        let mut statement = self.conn.prepare_cached(&SQL)?;
        let rows = statement
            .query_map(params![deployment_id, MAX_SERVING_INSTANCES as i64], |r| {
                Ok(ServingInstanceRow {
                    instance_index: r.get(0)?,
                    generation: r.get(1)?,
                    revision: r.get(2)?,
                    binding_id: r.get(3)?,
                    incarnation: r.get(4)?,
                    host_id: r.get(5)?,
                    remote_host: r.get(6)?,
                    launch_command_id: r.get(7)?,
                    dispatch_open: r.get(8)?,
                    engine_exited: r.get(9)?,
                    group: r.get(10)?,
                    local_tensor_parallel: r.get::<_, u32>(11)?.max(1),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The retained binding of exactly the instance incarnation `generation`
    /// names, with its dispatch gate. `None` once that incarnation holds no
    /// binding (stopped, replaced, or never launched): a lease granted for it
    /// must then not be forwarded anywhere else (ADR 0013 §10).
    pub fn serving_binding_at(
        &self,
        deployment_id: &str,
        generation: i64,
    ) -> Result<Option<(StoredRuntimeBinding, bool)>, LifecycleError> {
        static SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
            format!(
                "SELECT b.id,{OPEN}
                   FROM deployment_instances i
                   JOIN deployments d ON d.id=i.deployment_id
                   JOIN runtime_bindings b ON b.deployment_id=i.deployment_id
                        AND b.instance_index=i.instance_index AND b.state!='released'
                  WHERE i.deployment_id=?1 AND i.generation=?2"
            )
        });
        let chosen: Option<(String, bool)> = self
            .conn
            .prepare_cached(&SQL)?
            .query_row(params![deployment_id, generation], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((id, open)) = chosen else {
            return Ok(None);
        };
        Ok(self.retained_binding(&id)?.map(|binding| (binding, open)))
    }

    /// #226 (SPEC §13.3 / T21): the newest released launch of instance
    /// `index` at `generation`. A launch that failed before readiness, or
    /// exited since, is released but wrote an engine log. Only the initialize
    /// step that launched it ties a binding to `generation`: a stop draws a
    /// new generation and steps on the launch it ends, so a stopped launch
    /// is never named for the stop's generation.
    pub fn released_launch_at(
        &self,
        deployment_id: &str,
        index: u32,
        generation: i64,
    ) -> Result<Option<ReleasedLaunch>, LifecycleError> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT b.revision,b.incarnation,ri.host_id FROM runtime_bindings b
                   LEFT JOIN remote_binding_ingress ri ON ri.binding_id=b.id
                  WHERE b.deployment_id=?1 AND b.instance_index=?2 AND b.state='released'
                    AND EXISTS(SELECT 1 FROM lifecycle_steps s
                                 JOIN lifecycle_runs r ON r.operation_id=s.operation_id
                                 JOIN operations o ON o.id=s.operation_id
                                WHERE s.binding_id=b.id AND r.generation=?3 AND o.kind='initialize')
                  ORDER BY b.rowid DESC LIMIT 1",
            )?
            .query_row(params![deployment_id, index, generation], |r| {
                Ok(ReleasedLaunch {
                    revision: r.get(0)?,
                    incarnation: r.get(1)?,
                    remote_host: r.get(2)?,
                })
            })
            .optional()?)
    }

    /// ADR 0032 §1, §2: the [`LaneEngine`] of retained binding `binding_id`,
    /// or `None` when it is released or its revision froze no effective
    /// configuration (treated as not capable).
    pub fn lane_engine(&self, binding_id: &str) -> Result<Option<LaneEngine>, LifecycleError> {
        // Read only; dropped without a commit.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        // (deployment, revision, placed host, device or GPU set (ADR 0035
        // §2), remote ingress host, cache_salt_supported)
        type Lane = (
            String,
            i64,
            Option<String>,
            Option<String>,
            Option<String>,
            bool,
        );
        let lane: Option<Lane> = tx
            .prepare_cached(
                "SELECT b.deployment_id,b.revision,i.host_id,COALESCE(i.device_set,i.device),r.host_id,
                        COALESCE(c.supported,0)
                   FROM runtime_bindings b
                   JOIN deployment_instances i ON i.deployment_id=b.deployment_id
                        AND i.instance_index=b.instance_index
                   LEFT JOIN remote_binding_ingress r ON r.binding_id=b.id
                   LEFT JOIN launch_cache_salt c ON c.binding_id=b.id
                  WHERE b.id=?1 AND b.state!='released'",
            )?
            .query_row([binding_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, i64>(5)? != 0,
                ))
            })
            .optional()?;
        let Some((deployment, revision, host, device, remote_host, cache_salt_supported)) = lane
        else {
            return Ok(None);
        };
        let raw = match crate::ordinary_lifecycle::frozen_on_device(
            &tx,
            &deployment,
            revision,
            host.as_deref(),
            device.as_deref(),
        ) {
            Ok((raw, _)) => raw,
            Err(LifecycleError::Conflict) => return Ok(None),
            Err(error) => return Err(error),
        };
        let Ok(effective) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Ok(None);
        };
        let text = |pointer: &str| {
            effective
                .pointer(pointer)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        let engine = text("/profile/engine");
        let tokenizer_workers = (text("/engine_config/engine").as_deref() == Some("sglang"))
            .then(|| effective.pointer("/engine_config/tokenizer_workers"))
            .flatten()
            .and_then(serde_json::Value::as_u64)
            .and_then(|workers| u32::try_from(workers).ok());
        // ADR 0037 §7: whether the launch was started with engine tracing,
        // as recorded before its Ready.
        let engine_trace = crate::engine_tracing::binding_traces(&tx, binding_id)?;
        Ok(Some(LaneEngine {
            engine,
            build_fingerprint: text("/profile/build_fingerprint"),
            tokenizer_workers,
            remote_host,
            engine_trace,
            cache_salt_supported,
        }))
    }

    /// SPEC §10: record whether retained binding `binding_id` proved
    /// `cache_salt` prefix-cache partitioning during readiness, before Ready.
    pub fn record_launch_cache_salt(
        &self,
        s: &crate::dispatch::CoordinatorSession,
        binding_id: &str,
        supported: bool,
    ) -> Result<(), LifecycleError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        crate::lifecycle::completion::check_session(&tx, s)?;
        let retained: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_bindings WHERE id=?1 AND state!='released')",
            [binding_id],
            |r| r.get(0),
        )?;
        if !retained {
            return Err(LifecycleError::Conflict);
        }
        tx.execute(
            "INSERT INTO launch_cache_salt(binding_id,supported) VALUES(?1,?2)
             ON CONFLICT(binding_id) DO UPDATE SET supported=excluded.supported",
            params![binding_id, i64::from(supported)],
        )?;
        tx.commit()?;
        Ok(())
    }
}
