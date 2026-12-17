//! The standalone role's reading of the machine's GPUs at start (issue 384).
//!
//! A start decides the memory shape it publishes (unified, or a `system`
//! domain plus one domain per card) from one `nvidia-smi` reading. A reading
//! that never came is not evidence about the machine, and the rule is that
//! uncertainty retains accounting. What a start does about it depends on
//! whether the state it is about to use already requires a card:
//!
//! - a stored generated policy with device domains: only a valid reading may
//!   change it. A missing tool, a tool this user cannot run and a tool that
//!   fails are all refused (`device_unobserved`, exit 4) after the reading is
//!   asked again for a bounded time, because losing sight of the tool is not
//!   the card going away;
//! - nothing stored, or a stored policy without device domains: nothing
//!   requires a card, so the role starts as it always has on a machine with no
//!   usable GPU, with a warning that names the failed reading;
//! - a reading that answers: its shape decides, and a confirmed change still
//!   migrates the stored policy.
//!
//! The decision is made under the controller lock and before the role writes
//! anything else (generated configuration, credentials, the store and its
//! migrations, the managed runtime).
use std::sync::Arc;
use std::time::Duration;

use keystone_agent::gpu_memory::{
    BootClock, BootRetry, GpuObservation, GpuObserver, GpuSample, GpuSampler, HostShape,
};
use keystone_config::effective::{DomainMemory, HostPolicy};
use keystone_domain::resources::MemoryObservation;
use keystone_store::resource_policy::StoredDeviceRequirement;

use crate::roles::StartError;

/// How a boot reads this machine's GPUs.
pub struct BootGpu {
    /// One reading, which tells a missing `nvidia-smi` from one this user
    /// cannot run and from one that fails.
    pub observe: Arc<GpuObserver>,
    /// How long a failing reading is asked again, where the state requires a
    /// card. A start that requires none asks once.
    pub retry: BootRetry,
    pub clock: Arc<dyn BootClock>,
}

/// The GPU readings of one standalone start: the boot's, which decides the
/// host's shape, and the sampler every later observation uses.
pub struct GpuSource {
    pub boot: BootGpu,
    pub runtime: Arc<GpuSampler>,
}

impl GpuSource {
    /// A source whose boot reading is one call of `gpu`: `None` is a machine
    /// with no `nvidia-smi`, as a test that states its GPUs means it.
    pub fn sampled(gpu: Arc<GpuSampler>) -> Self {
        let boot = gpu.clone();
        Self {
            boot: BootGpu {
                observe: Arc::new(move || {
                    boot().map_or(GpuObservation::NoNvidia, GpuObservation::Sample)
                }),
                retry: BootRetry::ONCE,
                clock: Arc::new(keystone_agent::gpu_memory::SystemClock::new()),
            },
            runtime: gpu,
        }
    }
}

/// What a start publishes from its boot reading.
pub struct BootShape {
    pub shape: HostShape,
    /// The sample the shape came from, when the tool answered.
    pub sample: Option<GpuSample>,
    /// A warning to print once at start: the reading failed and nothing
    /// required a card, so the role starts as it would with no usable GPU.
    pub warning: Option<String>,
}

pub enum Judgement {
    Settled(BootShape),
    /// The stored policy could not be read without recovering the store; ask
    /// again through the opened store.
    Pending,
}

/// Read the GPUs for a boot decision (blocking: run it off the async threads).
/// A failing tool is asked again within `boot.retry` only when `requirement`
/// says the state needs a card.
pub fn read(boot: &BootGpu, requirement: StoredDeviceRequirement) -> GpuObservation {
    let retry = match requirement {
        StoredDeviceRequirement::None => BootRetry::ONCE,
        StoredDeviceRequirement::Device | StoredDeviceRequirement::Unknown => boot.retry,
    };
    keystone_agent::gpu_memory::observe_at_boot_with(
        boot.observe.as_ref(),
        retry,
        boot.clock.as_ref(),
    )
}

/// What the reading says, given what the state requires. See the module
/// documentation for the three cases.
pub fn judge(
    observation: &GpuObservation,
    requirement: StoredDeviceRequirement,
    window: Duration,
) -> Result<Judgement, StartError> {
    if let GpuObservation::Sample(sample) = observation {
        if !sample.devices.is_empty() {
            let shape =
                keystone_agent::gpu_memory::shape(observation).map_err(StartError::GpuTopology)?;
            return Ok(Judgement::Settled(BootShape {
                shape,
                sample: Some(sample.clone()),
                warning: None,
            }));
        }
    }
    // No device was read: a missing tool, one this user cannot run, one that
    // failed, or (a test's pinned reading) an answer that lists none.
    match requirement {
        StoredDeviceRequirement::Device => Err(refusal(observation, window)),
        StoredDeviceRequirement::Unknown => Ok(Judgement::Pending),
        StoredDeviceRequirement::None => Ok(Judgement::Settled(BootShape {
            shape: HostShape::NoGpu,
            sample: None,
            warning: warning(observation),
        })),
    }
}

fn why(observation: &GpuObservation) -> &'static str {
    observation
        .why_unread()
        .unwrap_or("nvidia-smi reported no GPU")
}

fn warning(observation: &GpuObservation) -> Option<String> {
    match observation {
        // No tool is the ordinary state of a machine without NVIDIA hardware.
        GpuObservation::NoNvidia => None,
        GpuObservation::Sample(_) => None,
        GpuObservation::NotRunnable | GpuObservation::Failed => Some(format!(
            "warning: this machine's GPUs could not be read: {}. Nothing here requires a \
             card, so the role is starting with one `unified` memory domain, as on a machine \
             with no usable GPU, and no deployment is sized for a card. If this machine has \
             one, restart the role once `nvidia-smi` answers: a reading that shows a card \
             replaces the generated resource policy then, and engines held under the old \
             one are stopped with verified cleanup first",
            why(observation)
        )),
    }
}

/// How a role whose state declares a card is told to state that the card is
/// gone. No command changes a generated policy and no setting states the shape,
/// so the only way is state the role has not used. A role that refused to start
/// cannot be drained, so the engines it left running are stopped first by
/// other means or kept accounted in the old directory.
const REMOVED_ON_PURPOSE: &str = "If the card was removed on purpose, nothing here can say so: \
     no command changes a generated policy and a refused role cannot be drained. Keep the old \
     state directory as it is (the engines it left running stay accounted there; stop them \
     first, by draining the role while it still runs), start the role on a new, empty state \
     directory (KEYSTONE_STATE_DIR), and apply the deployments again; credentials and \
     deployments are not carried over";

/// The refusal of a start whose state requires a card and whose reading did
/// not show one. It names the failed telemetry and the ways out, and says only
/// what holds: this attempt did not replace the stored policy.
fn refusal(observation: &GpuObservation, window: Duration) -> StartError {
    let advice = match observation {
        GpuObservation::Failed => format!(
            "It was asked again for {} s. Make `nvidia-smi` answer (check the NVIDIA driver), \
             then start again; a service unit restarts the role by itself. `No devices were \
             found` (exit status 6 or 9) is this case too: a card that has not come up prints \
             it. {REMOVED_ON_PURPOSE}",
            window.as_secs()
        ),
        GpuObservation::NotRunnable => "Let this user run it (check its execute permission, \
             its directory and that its file system allows execution), then start again"
            .to_owned(),
        GpuObservation::NoNvidia | GpuObservation::Sample(_) => format!(
            "If the NVIDIA tools are installed elsewhere, put their directory on the role's \
             PATH and start again. {REMOVED_ON_PURPOSE}"
        ),
    };
    StartError::GpuUnobserved(format!(
        "device_unobserved: {}, and this state's resource policy declares GPU memory \
         domains, so only a reading that shows the cards can change it. The start was \
         refused and this attempt did not replace the stored policy. {advice}",
        why(observation)
    ))
}

/// A reading taken later on the start path (a migration's observations, the
/// policy's publication) that lacks a device domain the policy declares, or
/// whose reading is older than the policy accepts: the same refusal, naming the
/// domains, instead of an invalid-observation error from the store. A reading
/// is judged by the age it has at `now`, the one consumption time the caller also
/// hands the store (the clock is read once), and is never renewed. `after`
/// says truthfully what this start had already written when it got here.
pub fn ensure_devices_observed(
    host: &HostPolicy,
    observations: &[MemoryObservation],
    now: i64,
    when: &str,
    after: &str,
) -> Result<(), StartError> {
    let fresh = |observation: &MemoryObservation| {
        (0..=host.observation_ttl_ms).contains(&(now - observation.sampled_at_ms))
    };
    let missing: Vec<&str> = host
        .domains
        .iter()
        .filter(|(_, domain)| domain.memory == DomainMemory::Device)
        .map(|(name, _)| name.as_str())
        .filter(|name| {
            !observations
                .iter()
                .any(|seen| seen.domain == *name && fresh(seen))
        })
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(StartError::GpuUnobserved(format!(
        "device_unobserved: nvidia-smi gave no fresh reading for {} {when} (none, or older \
         than the {} ms the policy accepts), so the policy cannot be justified by an \
         observation of the card. {after} Start again once `nvidia-smi` answers promptly",
        missing.join(", "),
        host.observation_ttl_ms
    )))
}
