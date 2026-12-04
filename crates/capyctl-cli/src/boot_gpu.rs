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

use capyctl_agent::gpu_memory::{
    BootClock, BootRetry, GpuObservation, GpuObserver, GpuSample, GpuSampler, HostShape,
};
use capyctl_config::effective::{DomainMemory, HostPolicy};
use capyctl_domain::resources::MemoryObservation;
use capyctl_store::resource_policy::StoredDeviceRequirement;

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
                clock: Arc::new(capyctl_agent::gpu_memory::SystemClock::new()),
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
    capyctl_agent::gpu_memory::observe_at_boot_with(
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
                capyctl_agent::gpu_memory::shape(observation).map_err(StartError::GpuTopology)?;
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

/// The refusal of a start whose state requires a card and whose reading did
/// not show one. It names the failed telemetry and what to do, and says only
/// what holds: the stored policy and deployments were not touched by this
/// attempt.
fn refusal(observation: &GpuObservation, window: Duration) -> StartError {
    let advice = match observation {
        GpuObservation::Failed => format!(
            "It was asked again for {} s. Make `nvidia-smi` answer (check the NVIDIA driver), \
             then start again; a service unit restarts the role by itself",
            window.as_secs()
        ),
        GpuObservation::NotRunnable => "Let this user run it (check its execute permission, \
             its directory and that its file system allows execution), then start again"
            .to_owned(),
        GpuObservation::NoNvidia | GpuObservation::Sample(_) => {
            "If the NVIDIA tools are installed elsewhere, put their directory on the role's \
             PATH and start again. If the card was removed on purpose, no command changes a \
             generated policy: drain the role (`capyctl drain standalone`) and start it with \
             a new, empty state directory (CAPYCTL_STATE_DIR), then apply the deployments \
             again"
                .to_owned()
        }
    };
    StartError::GpuUnobserved(format!(
        "device_unobserved: {}, and this state's resource policy declares GPU memory \
         domains, so only a reading that shows the cards can change it. The start was \
         refused; the stored policy and deployments were not changed. {advice}",
        why(observation)
    ))
}

/// A reading used later on the start path (a migration's observations, the
/// policy's publication) that lacks a device domain the policy declares: the
/// same refusal, naming the domains, instead of an invalid-observation error
/// from the store.
pub fn ensure_devices_observed(
    host: &HostPolicy,
    observations: &[MemoryObservation],
    when: &str,
) -> Result<(), StartError> {
    let missing: Vec<&str> = host
        .domains
        .iter()
        .filter(|(_, domain)| domain.memory == DomainMemory::Device)
        .map(|(name, _)| name.as_str())
        .filter(|name| !observations.iter().any(|seen| seen.domain == *name))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(StartError::GpuUnobserved(format!(
        "device_unobserved: nvidia-smi answered at start but gave no fresh reading for {} {when}, \
         so the policy cannot be justified by an observation of the card. This attempt changed \
         no stored policy; start again once `nvidia-smi` answers promptly",
        missing.join(", ")
    )))
}

/// The boot sample as the sampler for the readings that follow it on the start
/// path, while it is fresh: the shape decision and the observations that
/// justify the policy then come from the same reading. Once it is older than
/// the cached readings' maximum age (or when there was none) a live reading is
/// taken instead, so a stale sample is never presented as fresh.
pub fn primed(boot: Option<GpuSample>, live: Arc<GpuSampler>) -> Arc<GpuSampler> {
    let max_age_ms = i64::try_from(capyctl_agent::gpu_memory::MAX_AGE.as_millis()).unwrap_or(0);
    Arc::new(move || {
        if let Some(sample) = &boot {
            let age = capyctl_protocol::now_unix_ms() - sample.sampled_at_ms;
            if (0..=max_age_ms).contains(&age) {
                return Some(sample.clone());
            }
        }
        live()
    })
}
