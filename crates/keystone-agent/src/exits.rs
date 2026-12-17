//! SPEC §13.2 (W13, G08): exits of owned engine processes, observed by the host.
//!
//! A Ready engine that dies without a Terminate is found here, not at the
//! controller's next probe. Every Ready launch this host claims is watched by the
//! exact group its native readiness recorded (PID, boot and start ticks). An
//! engine process of that group (not a helper, ADR 0027) that is gone on this
//! boot is an exit: it is journaled (with the exit code or signal when this
//! host's launcher reaped it) and reported to the controller as a `MemberExit`,
//! which closes that instance's dispatch and drives its verified cleanup.
//!
//! Nothing here releases a claim, terminates a process or restarts an engine.
//! The claim stays until an authenticated Terminate proves the whole recorded
//! group gone (SPEC §13.2); an exit report is not that proof.
use crate::journal::HostJournal;
use keystone_domain::completion::ProcessIdentity;
use keystone_protocol::execution::MemberCommand;
use keystone_protocol::reports::{ExitStatus, MemberExit};
use std::sync::Arc;
use std::time::Duration;

/// How often Ready groups are checked. An exit reaches the controller within
/// about one period plus the session's delivery (the W13 target is ~1 s).
pub const EXIT_SCAN_INTERVAL: Duration = Duration::from_millis(250);
/// A reported exit is reported again this often while its launch is still
/// claimed Ready, so a report lost with a session, or one the controller could
/// not act on yet, is not lost for good. The controller treats repeats as one.
pub const EXIT_RESEND_INTERVAL: Duration = Duration::from_secs(5);

/// One Ready launch with an exited member.
pub struct ExitedLaunch {
    /// The retained launch command (its owned handle is the command id).
    pub command: MemberCommand,
    pub exit: MemberExit,
}

/// Every Ready or parked launch this host claims that has a member exited on
/// this boot (a parked one is reported only; nothing changes its residency),
/// with the observed absences journaled. The API process is primary when it
/// exited because the launcher can reap its status; all other absences from
/// the same scan accompany it, without claiming an exit order.
/// ADR 0028 §11: a group worker's launch is watched from its Launch on, and
/// its exit is reported under the member's own roles (`worker-<r>`), the ones
/// its Launch reported and the controller recorded. ADR 0033 §§3, 5: a
/// launch's LMCache server (its `lmcache` leader) is watched too, Ready and
/// parked (a restart-parked launch is its server alone); its exit is reported
/// under the server's role, after any engine exit. ADR 0035 §7: a rank
/// process of a launch on several GPUs, journaled `rank-N` by its readiness
/// (or a worker that is a rank), is an engine process: its exit is the
/// engine's, reported under its rank role, and the controller names its rank
/// and GPU (`engine_rank_exited`) and stops the whole group.
pub fn scan(journal: &Arc<HostJournal>, host_id: &str, now_ms: i64) -> Vec<ExitedLaunch> {
    let Ok(ready) = journal.ready_launches() else {
        return Vec::new();
    };
    let mut exited = Vec::new();
    for (command, group) in ready {
        // ADR 0027: a helper (an idle compile worker) exits on its own; only
        // the engine's own processes are watched. Terminate still ends helpers.
        let mut watched = keystone_domain::completion::engine_members(&group);
        watched.sort_by_key(|p| (p.role != "api", p.role.clone(), p.pid));
        watched.extend(
            group
                .iter()
                .filter(|p| p.role == keystone_domain::completion::LMCACHE_ROLE)
                .cloned(),
        );
        watched.retain(keystone_launchers::process_absence::exit_observed);
        let Some((process, also_exited)) = watched.split_first() else {
            continue;
        };
        let handle = command.identity.command_id.clone();
        let Ok((code, signal, observed_at_ms)) =
            journal.record_member_exit(&handle, process, reaped(process), now_ms)
        else {
            continue;
        };
        let status = match (code, signal) {
            (Some(code), None) => ExitStatus::Code(code),
            (None, Some(signal)) if (1..=64).contains(&signal) => ExitStatus::Signal(signal),
            _ => ExitStatus::Unobserved,
        };
        // Capture the complete scan before any report can trigger Terminate.
        // Otherwise an API or lower-rank exit can hide a rank that also died.
        // SPEC §13.2: retries retain journaled observation times. A batch
        // advances only when it includes a newly observed process exit.
        let Ok(observed_at_ms) = also_exited.iter().try_fold(observed_at_ms, |latest, p| {
            journal
                .record_member_exit(&handle, p, reaped(p), now_ms)
                .map(|(_, _, observed)| latest.max(observed))
        }) else {
            continue;
        };
        exited.push(ExitedLaunch {
            exit: MemberExit {
                host_id: host_id.to_owned(),
                deployment_id: command.identity.deployment_id.clone(),
                generation: command.identity.generation,
                owned_handle: handle,
                process: crate::journal::reported_identity(&command, process),
                also_exited: also_exited
                    .iter()
                    .map(|p| crate::journal::reported_identity(&command, p))
                    .collect(),
                status,
                observed_at_ms,
            },
            command,
        });
    }
    exited
}

/// How the process ended, when this host's launcher reaped it.
fn reaped(process: &ProcessIdentity) -> (Option<i32>, Option<i32>) {
    match keystone_launchers::reaped::status_of(process) {
        Some(keystone_launchers::reaped::ReapedStatus::Code(code)) => (Some(code), None),
        Some(keystone_launchers::reaped::ReapedStatus::Signal(signal)) => (None, Some(signal)),
        None => (None, None),
    }
}
