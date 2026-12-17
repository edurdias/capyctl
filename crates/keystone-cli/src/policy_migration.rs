//! The start-time migration of standalone's generated resource policy.
//!
//! ADR 0019 (upgrade of a generated policy): standalone generates its host's
//! policy from the machine it observes. When this start observes a different
//! shape than the stored policy describes (0.1.0-rc.4 recorded a discrete-GPU
//! machine as one `unified` domain), the stored policy is replaced here,
//! before it is published:
//!
//! 1. every deployment that still holds memory under the previous policy is
//!    stopped by the ordinary Stop, whose verified cleanup is the only thing
//!    that releases its charge (SPEC §7, §13.2: nothing is released on the
//!    observation alone). A Stop that cannot prove its engine gone keeps the
//!    reservation, and the start is refused naming the deployment;
//! 2. the policy is replaced in one store transaction
//!    ([`keystone_store::Store::migrate_generated_resource_policy`]);
//! 3. each deployment resolved against the previous policy is accepted again
//!    from its stored document as a new revision for this machine, so the next
//!    request starts it on the new shape. One that does not resolve here is
//!    named in the notice with what to do.
//!
//! The migration notice is printed once: the next start finds the policy
//! current. Hand-written host policies never reach this module.

use std::time::{Duration, Instant};

use keystone_config::effective::HostPolicy;
use keystone_controller::coordinator::{CoordinatorCommands, ServiceObservation};
use keystone_management::configuration::ConfigurationSource;
use keystone_store::resource_policy::GeneratedPolicyMigration;

/// How often the migration re-reads the ledger while the Stops run.
const POLL: Duration = Duration::from_millis(200);

/// The principal the migration's commands are recorded under.
const PRINCIPAL: &str = "standalone";

fn failed(message: String) -> crate::roles::StartError {
    crate::roles::StartError::Deploy(message)
}

/// What a start's migration did: the notices to print once the start finishes
/// (none when nothing changed) and, for a later refusal that must say what was
/// already written, whether the stored policy was replaced and how many
/// deployments were re-sized.
#[derive(Debug, Default)]
pub struct MigrationOutcome {
    pub notices: Vec<String>,
    pub replaced_policy: bool,
    pub resized_deployments: usize,
}

impl MigrationOutcome {
    /// What this start had written, for a refusal that comes after it.
    pub fn written(&self) -> String {
        if self.replaced_policy {
            format!(
                "This start had already replaced the generated policy and re-sized {} \
                 deployment(s) (its migration notice is printed only by a start that \
                 finishes); `keystone status` shows the result.",
                self.resized_deployments
            )
        } else {
            "This attempt did not replace the stored policy.".to_owned()
        }
    }
}

/// Migrate the embedded host's generated policy to `host` when the machine
/// changed shape, then re-size the deployments resolved for another shape.
///
/// `stop_bound` bounds the whole wait for the Stops' verified cleanup.
pub async fn migrate(
    commands: &CoordinatorCommands,
    configuration: &dyn ConfigurationSource,
    observation: &dyn ServiceObservation,
    host: &HostPolicy,
    stop_bound: Duration,
) -> Result<MigrationOutcome, crate::roles::StartError> {
    migrate_with_installer_reconcile(
        commands,
        configuration,
        observation,
        host,
        stop_bound,
        None::<fn() -> std::future::Ready<()>>,
    )
    .await
}

/// [`migrate`], reconciling retained engine-installation charges once through
/// host-verified exit proof before refusing policy replacement (ADR 0044 §4).
pub async fn migrate_with_installer_reconcile<F, Fut>(
    commands: &CoordinatorCommands,
    configuration: &dyn ConfigurationSource,
    observation: &dyn ServiceObservation,
    host: &HostPolicy,
    stop_bound: Duration,
    reconcile_installers: Option<F>,
) -> Result<MigrationOutcome, crate::roles::StartError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let deadline = Instant::now() + stop_bound;
    let mut replaced_policy = false;
    let mut stopping: Vec<(String, String)> = Vec::new();
    let mut refusals: std::collections::BTreeMap<String, String> = Default::default();
    let mut notices = Vec::new();
    let mut reconcile_installers = reconcile_installers;
    loop {
        let observations = observation
            .observe(host.name.clone())
            .await
            .map_err(|error| failed(error.to_string()))?;
        let now = commands
            .now_ms()
            .map_err(|error| failed(error.to_string()))?;
        // Issue 384: a device domain without a fresh reading is the start's
        // telemetry refusal, not the store's invalid-observation error.
        crate::boot_gpu::ensure_devices_observed(
            host,
            &observations,
            now,
            "when the role checked its stored policy",
            "This attempt did not replace the stored policy.",
        )?;
        let outcome = {
            let owner = commands
                .owner_for_read()
                .map_err(|error| failed(error.to_string()))?;
            owner
                .store()
                .migrate_generated_resource_policy(owner.session(), host, &observations, now)
                .map_err(|error| failed(format!("resource policy migration: {error}")))?
        };
        match outcome {
            GeneratedPolicyMigration::NotNeeded => break,
            GeneratedPolicyMigration::Migrated {
                previous_domains,
                current_domains,
                revision,
                ..
            } => {
                let mut notice = if previous_domains == current_domains {
                    format!(
                        "the resource policy keystone generated for this machine was replaced \
                         (revision {revision}): its engine port range or device map changed"
                    )
                } else {
                    format!(
                        "this machine's memory shape changed, so the resource policy keystone \
                         generated for it was replaced (revision {revision}): domains [{}] are \
                         now [{}]",
                        previous_domains.join(", "),
                        current_domains.join(", ")
                    )
                };
                if !stopping.is_empty() {
                    let names: Vec<&str> = stopping.iter().map(|(_, name)| name.as_str()).collect();
                    notice.push_str(&format!(
                        "; stopped with verified cleanup first: {}",
                        names.join(", ")
                    ));
                }
                notices.push(notice);
                replaced_policy = true;
                break;
            }
            GeneratedPolicyMigration::ChargesRemain {
                previous_domains,
                current_domains,
                charges,
            } => {
                if charges.iter().any(|c| c.deployment_id.is_none()) {
                    if let Some(reconcile) = reconcile_installers.take() {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if !remaining.is_zero() {
                            let _ = tokio::time::timeout(remaining, reconcile()).await;
                            continue;
                        }
                    }
                }
                for charge in &charges {
                    let Some(deployment_id) = &charge.deployment_id else {
                        return Err(failed(format!(
                            "engine installation {} still holds memory under the previous resource policy; \
                             inspect or cancel that operation and prove its worker has exited before \
                             restarting with the changed memory layout; no memory was released",
                            charge.owner_id
                        )));
                    };
                    if stopping.iter().any(|(id, _)| id == deployment_id) {
                        continue;
                    }
                    let (name, revision) = commands
                        .read(|store| {
                            Ok((
                                store
                                    .get_deployment(deployment_id)?
                                    .map(|d| d.name)
                                    .unwrap_or_else(|| deployment_id.clone()),
                                store.current_revision(deployment_id)?,
                            ))
                        })
                        .map_err(|error| failed(error.to_string()))?;
                    let Some(revision) = revision else {
                        continue;
                    };
                    // SPEC §6.3: an ordinary Stop, so the deployment stays
                    // eligible for on-demand activation on the new shape.
                    let key = format!("policy-migration-stop-{}-{revision}-{now}", deployment_id);
                    let stop_deadline = now
                        .saturating_add(i64::try_from(stop_bound.as_millis()).unwrap_or(i64::MAX));
                    match commands.stop(PRINCIPAL, deployment_id, revision, &key, stop_deadline) {
                        Ok(_) => {}
                        // SPEC §4.3: the restarted coordinator adopts the
                        // launches its previous session left before a Stop
                        // can reach them; until then the Stop is refused and
                        // is asked again (bounded by `stop_bound`).
                        Err(error) => {
                            refusals.insert(name.clone(), error.to_string());
                            continue;
                        }
                    }
                    refusals.remove(&name);
                    stopping.push((deployment_id.clone(), name));
                }
                if Instant::now() >= deadline {
                    let names: Vec<String> = charges
                        .iter()
                        .map(|charge| {
                            let name = stopping
                                .iter()
                                .find(|(id, _)| Some(id) == charge.deployment_id.as_ref())
                                .map_or_else(|| charge.owner_id.clone(), |(_, name)| name.clone());
                            match refusals.get(&name) {
                                Some(refusal) => {
                                    format!("{name} (its Stop was refused: {refusal})")
                                }
                                None => name,
                            }
                        })
                        .collect();
                    return Err(failed(format!(
                        "this machine's memory shape changed (domains [{}] are now [{}]); the \
                         engines of {} could not be proven stopped within {} s, so their memory \
                         stays reserved under the previous resource policy and nothing was \
                         released. Start again to retry",
                        previous_domains.join(", "),
                        current_domains.join(", "),
                        names.join(", "),
                        stop_bound.as_secs()
                    )));
                }
                tokio::time::sleep(POLL).await;
            }
        }
    }
    let (resize_notices, resized_deployments) = resize(commands, configuration, &host.name)?;
    notices.extend(resize_notices);
    Ok(MigrationOutcome {
        notices,
        replaced_policy,
        resized_deployments,
    })
}

/// Accept every deployment resolved against another policy context again,
/// from its stored document, as a new revision for the current one.
fn resize(
    commands: &CoordinatorCommands,
    configuration: &dyn ConfigurationSource,
    host: &str,
) -> Result<(Vec<String>, usize), crate::roles::StartError> {
    let stale = {
        let owner = commands
            .owner_for_read()
            .map_err(|error| failed(error.to_string()))?;
        owner
            .store()
            .deployments_resolved_elsewhere(host)
            .map_err(|error| failed(format!("resource policy migration: {error}")))?
    };
    let (mut resized, mut refused, mut skipped) = (Vec::new(), Vec::new(), Vec::new());
    for deployment in stale {
        // Re-review: a revision without a stored document cannot be accepted
        // again; it is named, never passed over silently.
        if deployment.config.is_none() {
            skipped.push(deployment.name);
            continue;
        }
        let key = format!(
            "policy-migration-resize-{}-{}",
            deployment.deployment_id, deployment.revision
        );
        match configuration.resize_for_policy(&key, &deployment.deployment_id, deployment.revision)
        {
            Ok(_) => resized.push(deployment.name),
            Err(failure) => refused.push(format!("{} ({failure:?})", deployment.name)),
        }
    }
    let resized_count = resized.len();
    let mut notices = Vec::new();
    if !resized.is_empty() {
        notices.push(format!(
            "re-sized for this machine's resource policy: {}",
            resized.join(", ")
        ));
    }
    if !refused.is_empty() {
        notices.push(format!(
            "these deployments were sized for another memory shape and do not resolve on this \
             machine as written, so they cannot start; deploy each again with a file for this \
             machine (`keystone deploy --file`): {}",
            refused.join(", ")
        ));
    }
    if !skipped.is_empty() {
        notices.push(format!(
            "these deployments were sized for another memory shape and have no stored \
             document to re-size them from, so they cannot start; deploy each again with a \
             file for this machine (`keystone deploy --file`): {}",
            skipped.join(", ")
        ));
    }
    Ok((notices, resized_count))
}
