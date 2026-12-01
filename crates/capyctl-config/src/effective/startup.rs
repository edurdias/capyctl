//! Owner decision 2026-09-23: the startup memory budget of a resolved revision.
//!
//! Admission reserves a launch's startup peak (its cold phase, ADR 0007) from
//! arm until Ready, then the steady request. The peak is declared as
//! `engine_config.memory.startup`, measured on a first run on a host (kept by
//! the store per revision, host and installation), or a conservative
//! placeholder default. This module names what the frozen revision says; the
//! store adds the measured case.

use super::EffectiveDeployment;
use capyctl_domain::launch::SettingSource;
use serde::Serialize;

/// ADR 0019 amendment 2026-11-30 / T54: the first load's host-RAM
/// placeholder, separate from VRAM and from an already charged CPU backup.
pub(super) fn host_estimate(
    settings: &capyctl_domain::launch::LaunchSettings,
    profile_args: &[String],
    ranks: u32,
    steady: i64,
    weights: Option<i64>,
) -> Result<Option<i64>, crate::ConfigError> {
    use capyctl_domain::launch::LaunchSettings;
    let eager = matches!(settings, LaunchSettings::Vllm(s) if s.renders_eager_loader());
    // The automatic Python loaders also accept .bin/.pt/.pth checkpoints
    // (agent checkpoint::WEIGHT_SUFFIXES), whose deserialization can hold
    // whole host tensors. Weight bytes alone do not prove safetensors mmap.
    let streaming = match settings {
        LaunchSettings::Llamacpp(_) => !profile_args
            .iter()
            .chain(settings.extra_args())
            .any(|arg| crate::engine_policy::normalize_option_name(arg) == "--no-mmap"),
        // ADR 0023 / ADR 0031: these engines must declare all resources.
        LaunchSettings::Tensorfold(_) | LaunchSettings::Custom(_) => return Ok(Some(steady)),
        LaunchSettings::Vllm(_) | LaunchSettings::Sglang(_) | LaunchSettings::TensorrtLlm(_) => {
            false
        }
    };
    if streaming {
        return Ok(Some(steady));
    }
    if weights.is_none() {
        return Ok(None);
    }
    // Every eager TP worker may read the same checkpoint files, not only
    // its GPU's tensor slice. llama.cpp's layer split uses one mmap process.
    let workers = if matches!(settings, LaunchSettings::Llamacpp(_)) {
        1
    } else {
        ranks
    };
    let eager = eager.then_some(super::EagerStartup::Capped(
        super::VLLM_EAGER_STARTUP_EXTRA_CAP_BYTES,
    ));
    let overhead = super::engine_host_overhead(ranks);
    let estimate = super::default_startup_bytes(0, weights, 0, Some(0), eager)
        .and_then(|load| load.checked_mul(i64::from(workers)))
        .and_then(|load| load.checked_add(overhead))
        .ok_or_else(|| {
            super::invalid(
                "engine_config.memory",
                "host startup memory arithmetic overflows",
            )
        })?;
    // A host_backed copy already contributes to steady. It is not a second
    // loader copy, and parking/deep parking never retain the loading transient.
    Ok(Some(estimate.max(steady)))
}

/// The current host-RAM placeholder for a replaceable discrete first start.
/// Old snapshots keep their encoded identity; their unmeasured starts use
/// this rule too. Measured and declared peaks are selected by the caller.
/// A loader that needs weights returns `None` until they have been sized.
pub fn estimated_startup_host(
    effective: &EffectiveDeployment,
    weights: Option<i64>,
) -> Result<Option<(String, i64)>, crate::ConfigError> {
    let Some(StartupMeasure::Domains { host, .. }) = startup_measure(effective) else {
        return Ok(None);
    };
    let steady = effective
        .resources
        .ready
        .allocations
        .iter()
        .filter(|a| a.domain == host)
        .map(|a| a.bytes)
        .sum();
    host_estimate(
        &effective.engine_config,
        &effective.profile.args,
        effective.local_tensor_parallel(),
        steady,
        weights,
    )
    .map(|bytes| bytes.map(|bytes| (host, bytes)))
}

/// Where a startup reservation came from (T14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartupProvenance {
    /// `engine_config.memory.startup`.
    Declared,
    /// The peak a first run on this host measured (the store's record).
    Measured,
    /// The placeholder `max(request + graphs, weights × 2.25 + margin)`
    /// (ADR 0014 amendment A8).
    Default,
    /// The cold phase of a declared `resources:` block.
    Resources,
    /// A revision resolved before the startup budget existed: the request.
    Request,
    /// Owner decision 2026-09-23: an unmeasured placeholder above the host's
    /// managed limit. The first start runs alone on its host, reserving the
    /// whole managed limit, and is measured there.
    WholeHost,
}

/// A startup reservation and its provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StartupBudget {
    /// The bytes the cold phase reserves, summed over its allocations.
    pub bytes: i64,
    pub provenance: StartupProvenance,
}

/// The startup budget the frozen revision states, before any measurement.
pub fn startup_budget(effective: &EffectiveDeployment) -> StartupBudget {
    let bytes = effective
        .resources
        .cold
        .allocations
        .iter()
        .fold(0_i64, |total, allocation| {
            total.saturating_add(allocation.bytes)
        });
    let settings = &effective.engine_config;
    let provenance = if settings.provenance().get("resources") != Some(&SettingSource::Derived) {
        StartupProvenance::Resources
    } else if settings.memory().startup_bytes.is_none() {
        StartupProvenance::Request
    } else if settings.provenance().contains_key("memory.startup") {
        StartupProvenance::Default
    } else {
        StartupProvenance::Declared
    };
    StartupBudget { bytes, provenance }
}

/// How a first run on a host measures a revision's startup peak, when its
/// frozen budget is only a placeholder (a declared startup or a declared cold
/// phase is the operator's and stays, so nothing is measured for it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupMeasure {
    /// One allocation on one memory pool (unified memory, or a host without
    /// a GPU domain): the largest drop in the pool's published availability.
    Pool { domain: String },
    /// ADR 0019 §3: a discrete GPU, whose cold phase charges the card and
    /// host RAM apart. Each is measured on its own from the launch's own
    /// processes: the card from the GPU memory the driver attributes to them,
    /// host RAM from their resident pages (`RssAnon` + `RssShmem`, ADR 0019
    /// §4), and each domain's estimate is replaced once it is measured.
    ///
    /// ADR 0035 §3: on N GPUs of one host, `device` is rank 0's domain, under
    /// which the largest figure any of the GPUs showed is recorded (keyed by
    /// N); it is applied to every GPU of a later start at that N
    /// ([`startup_device_domains`]).
    Domains { device: String, host: String },
}

/// ADR 0035 §3: every device domain the cold phase charges, in rank order:
/// one on a single GPU, N on N GPUs of one host, none on a unified host.
pub fn startup_device_domains(effective: &EffectiveDeployment) -> Vec<String> {
    effective
        .resources
        .cold
        .allocations
        .iter()
        .filter(|a| {
            effective
                .host
                .domains
                .get(&a.domain)
                .is_some_and(|d| d.memory == super::DomainMemory::Device)
        })
        .map(|a| a.domain.clone())
        .collect()
}

/// A cold phase that charges a discrete GPU more than the card's managed
/// limit, while that limit is all admission may ever reserve there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StartupOverLimit {
    /// The host the revision was resolved on. Another host, or another GPU
    /// of the same host, may still hold the start.
    pub host: String,
    /// The card's device domain.
    pub domain: String,
    /// What the first start charges the card.
    pub bytes: i64,
    /// The card's managed limit.
    pub limit_bytes: i64,
}

/// #219 (ADR 0019 §3): the first card of this resolution whose startup
/// charge in the frozen cold phase is above its managed limit. A start on
/// that card is never admitted: unlike one pool (whose first start runs
/// alone on the host, owner decision 2026-09-23) a card has no solo first
/// start, so an estimate is never measured there, and a declared peak is
/// never replaced. It names one host and card: placement resolves every
/// allowed host and GPU on its own. `None` when every card holds its charge,
/// and on a host without a device domain.
pub fn startup_over_limit(effective: &EffectiveDeployment) -> Option<StartupOverLimit> {
    effective
        .resources
        .cold
        .allocations
        .iter()
        .find_map(|allocation| {
            let domain = effective.host.domains.get(&allocation.domain)?;
            (domain.memory == super::DomainMemory::Device
                && allocation.bytes > domain.managed_limit)
                .then(|| StartupOverLimit {
                    host: effective.host.name.clone(),
                    domain: allocation.domain.clone(),
                    bytes: allocation.bytes,
                    limit_bytes: domain.managed_limit,
                })
        })
}

/// Owner decision 2026-09-23: lay the startup figures a launch plan carries
/// (the peak the server reserved) over the cold phase a host resolved
/// itself, each never below that host's steady charge on the domain. One
/// allocation takes `startup_bytes`. ADR 0019 §3 (amendment A2): on a
/// discrete GPU whose estimate may be replaced, `startup_bytes` is the
/// card's (ADR 0035 §3: each GPU's) and `startup_host_bytes` host RAM's.
/// #219: the server sends both for an unmeasured start too, so a host that
/// resolves the startup estimate by an older rule charges the server's
/// figure. Declared budgets stay; A25's declared card peak leaves host RAM
/// independent (T54).
pub fn apply_planned_startup(
    effective: &mut EffectiveDeployment,
    startup_bytes: Option<i64>,
    startup_host_bytes: Option<i64>,
) {
    // ADR 0014 A25 / T52: a declared fixed-share peak freezes the card
    // (or unified pool). ADR 0019 / T54: host RAM remains independent.
    let declared_share = effective.engine_config.memory().share.is_some()
        && startup_budget(effective).provenance == StartupProvenance::Declared;
    if declared_share && startup_device_domains(effective).is_empty() {
        return;
    }
    if let (Some(startup), [cold], [ready]) = (
        startup_bytes,
        effective.resources.cold.allocations.as_mut_slice(),
        effective.resources.ready.allocations.as_slice(),
    ) {
        cold.bytes = startup.max(ready.bytes);
    }
    let (Some(device_startup), Some(host_startup), Some(StartupMeasure::Domains { host, .. })) = (
        startup_bytes,
        startup_host_bytes,
        startup_measure(effective),
    ) else {
        return;
    };
    let devices = startup_device_domains(effective);
    let steady = |domain: &str| {
        effective
            .resources
            .ready
            .allocations
            .iter()
            .filter(|ready| ready.domain == domain)
            .fold(0_i64, |sum, ready| sum.saturating_add(ready.bytes))
    };
    let charges: Vec<(String, i64)> = devices
        .iter()
        .map(|device| (device.clone(), device_startup.max(steady(device))))
        .chain([(host.clone(), host_startup.max(steady(&host)))])
        .collect();
    for cold in &mut effective.resources.cold.allocations {
        if let Some((_, bytes)) = charges
            .iter()
            .find(|(domain, _)| *domain == cold.domain && (!declared_share || *domain == host))
        {
            cold.bytes = *bytes;
        }
    }
}

/// Which domains may supply startup evidence. Placeholders are replaceable.
/// T54 / A25: beside a declared fixed-share card peak, only host RAM may be
/// replaced; callers must retain the declared device allocations.
pub fn startup_measure(effective: &EffectiveDeployment) -> Option<StartupMeasure> {
    let provenance = startup_budget(effective).provenance;
    // T54 / A25: only host RAM is replaceable beside a declared card peak.
    let declared_card = provenance == StartupProvenance::Declared
        && effective.engine_config.memory().share.is_some()
        && !startup_device_domains(effective).is_empty();
    if !matches!(
        provenance,
        StartupProvenance::Default | StartupProvenance::Request
    ) && !declared_card
    {
        return None;
    }
    let on_device = |domain: &str| {
        effective
            .host
            .domains
            .get(domain)
            .map(|d| d.memory == super::DomainMemory::Device)
    };
    match effective.resources.cold.allocations.as_slice() {
        [allocation] => Some(StartupMeasure::Pool {
            domain: allocation.domain.clone(),
        }),
        [a, b] => match (on_device(&a.domain)?, on_device(&b.domain)?) {
            (true, false) => Some(StartupMeasure::Domains {
                device: a.domain.clone(),
                host: b.domain.clone(),
            }),
            (false, true) => Some(StartupMeasure::Domains {
                device: b.domain.clone(),
                host: a.domain.clone(),
            }),
            _ => None,
        },
        // ADR 0035 §3: N GPUs (one rank each) and the host's RAM.
        allocations if allocations.len() > 2 => {
            let (devices, hosts): (Vec<&super::Allocation>, Vec<&super::Allocation>) = allocations
                .iter()
                .partition(|a| on_device(&a.domain) == Some(true));
            match (devices.first(), hosts.as_slice()) {
                (Some(device), [host]) if on_device(&host.domain) == Some(false) => {
                    Some(StartupMeasure::Domains {
                        device: device.domain.clone(),
                        host: host.domain.clone(),
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Owner decision 2026-09-23: the checks a declared `memory.startup` must pass
/// without a host (`validate config` with no `--host`): a positive quantity,
/// not below a declared request, and not beside a declared `resources:` block.
/// Resolution against a host repeats them.
pub fn validate_declared_startup(deployment: &serde_json::Value) -> Result<(), crate::ConfigError> {
    use super::{invalid, parse_bytes};
    const PATH: &str = "engine_config.memory.startup";
    let memory = &deployment["engine_config"]["memory"];
    let Some(text) = memory.get("startup") else {
        return Ok(());
    };
    let peak = parse_bytes(
        text.as_str()
            .ok_or_else(|| invalid(PATH, "must be a byte quantity"))?,
    )?;
    if peak <= 0 {
        return Err(invalid(PATH, "must be positive"));
    }
    if deployment.get("resources").is_some() {
        return Err(invalid(
            PATH,
            "a deployment that declares its resources states its startup peak as the cold \
             phase; remove memory.startup or the resources block",
        ));
    }
    if let Some(request) = memory.get("request").and_then(serde_json::Value::as_str) {
        if peak < parse_bytes(request)? {
            return Err(invalid(
                PATH,
                "the startup peak cannot be below the steady memory request",
            ));
        }
    }
    Ok(())
}
