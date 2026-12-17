//! SPEC §7.2 / ADR 0019: the memory of each NVIDIA GPU on this host.
//!
//! A discrete GPU's VRAM is a physical domain distinct from host RAM; an
//! integrated device (GB10) reports `[N/A]` memory because it has none of its
//! own, which is how a unified host is recognised — never from a product name.
//! Sampling runs `nvidia-smi` ([`nvidia_smi`]: a fixed path, else the role's
//! `PATH`) with a cleared environment, bounded in time and output, exactly like
//! `process_residency`. Every parse failure invalidates the whole sample: an
//! unknown device closes admission on its domain (SPEC §7.2), it is never
//! filled in.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The bound on one `nvidia-smi` run.
pub const BOUND: Duration = Duration::from_secs(3);
/// The most output one run may produce; more invalidates the sample.
pub const MAX_OUTPUT: usize = 64 * 1024;
const MIB: i64 = 1 << 20;
/// Driver rounding between `used + free` and `total`.
const SLACK: i64 = 64 * MIB;
const QUERY: &str = "--query-gpu=index,uuid,pci.bus_id,name,memory.total,memory.used,memory.free";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuMemory {
    pub total_bytes: i64,
    pub used_bytes: i64,
    pub free_bytes: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuDevice {
    pub index: u32,
    pub uuid: String,
    pub pci_bus_id: String,
    pub name: String,
    /// `None` for an integrated device sharing host memory.
    pub memory: Option<GpuMemory>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuSample {
    pub devices: Vec<GpuDevice>,
    pub sampled_at_ms: i64,
}

/// What one attempt to read this machine's GPUs found.
///
/// The outcomes are different facts and must never be folded into one: an
/// answer, the absence of the tool that answers, a tool this process cannot
/// run, and a tool that ran and did not answer. Only an answer says what the
/// hardware is. The others say what could not be seen, and a caller that holds
/// a known device requirement keeps it across all three.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuObservation {
    /// `nvidia-smi` answered. A real run answers with at least one device; a
    /// pinned test reading ([`TEST_PINNED_GPU_ENV`]) may state none.
    Sample(GpuSample),
    /// No `nvidia-smi` was found where this process looks ([`NvidiaSmi`]).
    /// That is the usual state of a machine with no NVIDIA driver, and also
    /// what a `PATH` that differs from the installation's looks like, so on
    /// its own it is never proof that a card is gone.
    NoNvidia,
    /// An `nvidia-smi` exists, or its metadata cannot be read, but this
    /// process cannot run it (no execute permission, a denied exec, a file
    /// system that forbids execution). Waiting does not change that.
    NotRunnable,
    /// `nvidia-smi` ran and failed, overran its bound, or printed nothing
    /// usable (empty, malformed, or a message such as `No devices were found`
    /// with exit status 6 or 9, which a card that is not ready also prints).
    /// Nothing is known about the hardware.
    Failed,
}

impl GpuObservation {
    /// The sample, when the tool answered.
    pub fn sample(&self) -> Option<&GpuSample> {
        match self {
            Self::Sample(sample) => Some(sample),
            Self::NoNvidia | Self::NotRunnable | Self::Failed => None,
        }
    }

    pub fn into_sample(self) -> Option<GpuSample> {
        match self {
            Self::Sample(sample) => Some(sample),
            Self::NoNvidia | Self::NotRunnable | Self::Failed => None,
        }
    }

    /// A short statement of why there is no reading, for a warning or a
    /// refusal; `None` for an answer.
    pub fn why_unread(&self) -> Option<&'static str> {
        match self {
            Self::Sample(_) => None,
            Self::NoNvidia => {
                Some("no nvidia-smi was found (looked in /usr/bin, /bin and the role's PATH)")
            }
            Self::NotRunnable => Some("an nvidia-smi exists but this user cannot run it"),
            Self::Failed => Some(
                "nvidia-smi is installed but gave no usable reading (it failed, timed out or \
                 printed nothing valid)",
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostShape {
    NoGpu,
    Unified,
    Discrete(Vec<GpuDevice>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GpuShapeError {
    #[error("unsupported_gpu_topology: integrated and discrete GPUs on one host")]
    MixedTopology,
    /// `nvidia-smi` is on this machine but gave no usable reading, so the
    /// shape is unknown: it is neither "no GPU" nor "unified".
    #[error(
        "device_unobserved: nvidia-smi gave no usable GPU reading (it could not be run, failed, \
         timed out or printed nothing valid), so this machine's GPU shape is not known and no \
         policy was written from a guess. Make `nvidia-smi` answer (check the NVIDIA driver), \
         then start again"
    )]
    Unobserved,
}

impl GpuShapeError {
    /// The stable error code (design §11).
    pub fn code(self) -> &'static str {
        match self {
            GpuShapeError::MixedTopology => "unsupported_gpu_topology",
            GpuShapeError::Unobserved => "device_unobserved",
        }
    }
}

pub type GpuSampler = dyn Fn() -> Option<GpuSample> + Send + Sync;

/// A boot-time reading of the GPUs that tells a missing tool from a failed
/// one ([`GpuObservation`]).
pub type GpuObserver = dyn Fn() -> GpuObservation + Send + Sync;

/// Longest a role waits, at boot, for a present but failing `nvidia-smi` to
/// answer, where the state it uses requires a card: no new attempt starts after
/// this. A service started at boot races the driver (module load, persistence
/// daemon), and a card is usually answering within seconds; half a minute
/// covers a slow one. The whole wait is this plus one attempt's bound
/// ([`BOOT_RUN_BOUND`]), because a run is bounded end to end. It is short
/// enough that a machine whose tool is simply broken is reported promptly, and
/// the packaged units restart a role that refuses with `device_unobserved`
/// (exit 4), so a card that takes longer is picked up by the next start.
pub const BOOT_RETRY_WINDOW: Duration = Duration::from_secs(30);
/// The pause between two boot attempts.
pub const BOOT_RETRY_PAUSE: Duration = Duration::from_secs(1);
/// The bound on one boot attempt: longer than [`BOUND`], because the first
/// run after the driver loads initialises the card and can outlast 3 s. A
/// healthy machine answers at the first attempt and waits for none of this.
pub const BOOT_RUN_BOUND: Duration = Duration::from_secs(10);

/// How long a boot keeps asking a present but failing `nvidia-smi`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BootRetry {
    /// No new attempt starts once this has elapsed since the first.
    pub window: Duration,
    /// The pause between attempts.
    pub pause: Duration,
}

impl BootRetry {
    /// The production bound ([`BOOT_RETRY_WINDOW`]).
    pub const BOOT: Self = Self {
        window: BOOT_RETRY_WINDOW,
        pause: BOOT_RETRY_PAUSE,
    };
    /// A single attempt.
    pub const ONCE: Self = Self {
        window: Duration::ZERO,
        pause: Duration::ZERO,
    };
}

/// The time source of a boot retry, so a test decides what the clock says
/// instead of racing the scheduler.
pub trait BootClock: Send + Sync {
    /// Time since this clock started.
    fn elapsed(&self) -> Duration;
    /// Wait `pause`.
    fn sleep(&self, pause: Duration);
}

/// The wall clock.
pub struct SystemClock(Instant);

impl SystemClock {
    pub fn new() -> Self {
        Self(Instant::now())
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl BootClock for SystemClock {
    fn elapsed(&self) -> Duration {
        self.0.elapsed()
    }
    fn sleep(&self, pause: Duration) {
        std::thread::sleep(pause);
    }
}

/// A clock that moves only when told to: a sleep advances it by exactly the
/// pause, and [`ManualClock::advance`] by an attempt's duration. For tests.
#[derive(Default)]
pub struct ManualClock(Mutex<Duration>);

impl ManualClock {
    pub fn advance(&self, by: Duration) {
        if let Ok(mut now) = self.0.lock() {
            *now += by;
        }
    }
}

impl BootClock for ManualClock {
    fn elapsed(&self) -> Duration {
        self.0.lock().map(|now| *now).unwrap_or_default()
    }
    fn sleep(&self, pause: Duration) {
        self.advance(pause);
    }
}

/// The boot retry a role uses: [`BootRetry::BOOT`]. A debug build (the test
/// profile) lets a test shorten the window with
/// [`TEST_BOOT_RETRY_WINDOW_MS_ENV`], so a process test of a refused start does
/// not wait the production 30 s; a release build compiles the read out.
pub fn boot_retry() -> BootRetry {
    #[cfg(debug_assertions)]
    if let Some(window) = std::env::var(TEST_BOOT_RETRY_WINDOW_MS_ENV)
        .ok()
        .and_then(|text| text.parse::<u64>().ok())
    {
        return BootRetry {
            window: Duration::from_millis(window),
            pause: Duration::from_millis(window.min(1000) / 10),
        };
    }
    BootRetry::BOOT
}

/// Test-only, never a user setting (debug builds only): the boot retry window
/// in milliseconds ([`boot_retry`]).
pub const TEST_BOOT_RETRY_WINDOW_MS_ENV: &str = "KEYSTONE_TEST_BOOT_RETRY_WINDOW_MS";

/// Read the GPUs for a boot decision: ask until `observe` gives a reading that
/// waiting cannot improve or the retry window is spent. Only
/// [`GpuObservation::Failed`] is asked again: an answer, a missing tool and a
/// tool that cannot be run are the same a second later. A healthy start
/// therefore never waits. Blocking: callers run it off the async threads.
/// Returns [`GpuObservation::Failed`] only when every attempt failed.
pub fn observe_at_boot(observe: &GpuObserver, retry: BootRetry) -> GpuObservation {
    observe_at_boot_with(observe, retry, &SystemClock::new())
}

/// [`observe_at_boot`] on `clock`. No attempt starts once `retry.window` has
/// elapsed on it, so the whole wait is the window plus one attempt's bound.
pub fn observe_at_boot_with(
    observe: &GpuObserver,
    retry: BootRetry,
    clock: &dyn BootClock,
) -> GpuObservation {
    let started = clock.elapsed();
    loop {
        let observation = observe();
        if observation != GpuObservation::Failed
            || clock.elapsed().saturating_sub(started) + retry.pause >= retry.window
        {
            return observation;
        }
        clock.sleep(retry.pause);
    }
}

/// How often a cached reading is refreshed when it is asked for: the load
/// report period (D9), the cadence the host already reports at.
pub const REFRESH: Duration = crate::load::DEFAULT_LOAD_INTERVAL;
/// A cached sample older than this is not reported: its device is unobserved.
pub const MAX_AGE: Duration = Duration::from_secs(5);

#[derive(Default)]
struct CacheState {
    /// When the last collector run finished, and what it found.
    last: Option<(Instant, Option<GpuSample>)>,
    running: bool,
}

/// SPEC §7.2 / ADR 0019: the last GPU sample, refreshed off the caller's
/// thread. The host session reads device memory from here on every
/// observation tick, and a collector bounded at [`BOUND`] (or one that hangs)
/// must never hold that loop: a delayed heartbeat suspends the host (5 s).
/// A reading never waits; with no fresh sample the device is unobserved,
/// which closes admission on its domain.
pub struct CachedGpuSampler {
    state: Mutex<CacheState>,
    sample: Arc<GpuSampler>,
    refresh: Duration,
    max_age: Duration,
}

impl CachedGpuSampler {
    /// A cache over `sample` with the default bounds.
    pub fn new(sample: Arc<GpuSampler>) -> Arc<Self> {
        Self::with_bounds(sample, REFRESH, MAX_AGE)
    }

    /// A cache over `sample`, refreshed when older than `refresh` and
    /// reported only while younger than `max_age`.
    pub fn with_bounds(sample: Arc<GpuSampler>, refresh: Duration, max_age: Duration) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            sample,
            refresh,
            max_age,
        })
    }

    /// The latest sample no older than the maximum age. Never blocks: when
    /// the sample is due, one collector run starts in the background (at
    /// most one at a time) and a later call reports what it found.
    pub fn current(self: &Arc<Self>) -> Option<GpuSample> {
        let mut state = self.state.lock().ok()?;
        let due = state
            .last
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= self.refresh);
        if due && !state.running {
            state.running = true;
            let this = self.clone();
            let spawned = std::thread::Builder::new()
                .name("keystone-gpu-memory".into())
                .spawn(move || {
                    // A panicking collector is a failed sample.
                    let sample =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (this.sample)()))
                            .ok()
                            .flatten();
                    if let Ok(mut state) = this.state.lock() {
                        state.last = Some((Instant::now(), sample));
                        state.running = false;
                    }
                });
            if spawned.is_err() {
                state.running = false;
            }
        }
        match &state.last {
            Some((at, sample)) if at.elapsed() < self.max_age => sample.clone(),
            _ => None,
        }
    }
}

impl CachedGpuSampler {
    /// A sample taken now, for a caller that may block (a launch's memory
    /// check runs on a blocking thread, never the session loop). The run is
    /// bounded: a collector that has not answered within [`BOUND`] and a
    /// second is abandoned and the device is unobserved. The result becomes
    /// the cached reading, so a failure is never masked by an older sample.
    pub fn fresh(self: &Arc<Self>) -> Option<GpuSample> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let sample = self.sample.clone();
        std::thread::Builder::new()
            .name("keystone-gpu-memory-now".into())
            .spawn(move || {
                // A panicking collector is a failed sample.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sample()))
                    .ok()
                    .flatten();
                let _ = sender.send(result);
            })
            .ok()?;
        let result = receiver
            .recv_timeout(BOUND + Duration::from_secs(1))
            .ok()
            .flatten();
        if let Ok(mut state) = self.state.lock() {
            state.last = Some((Instant::now(), result.clone()));
        }
        result
    }
}

/// A MiB field in bytes; `Ok(None)` when the device has no memory of its own.
fn mib(field: &str) -> Result<Option<i64>, ()> {
    match field {
        "[N/A]" | "[Not Supported]" => Ok(None),
        text => {
            let value: i64 = text.parse().map_err(|_| ())?;
            if value < 0 {
                return Err(());
            }
            value.checked_mul(MIB).map(Some).ok_or(())
        }
    }
}

/// Parse `nvidia-smi --query-gpu=... --format=csv,noheader,nounits`.
/// `None` when anything is malformed: the sample is closed, never repaired.
pub fn parse_query_gpu(text: &str, sampled_at_ms: i64) -> Option<GpuSample> {
    if text.len() > MAX_OUTPUT || sampled_at_ms < 0 {
        return None;
    }
    let mut devices = Vec::new();
    let (mut indexes, mut uuids) = (BTreeSet::new(), BTreeSet::new());
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        let [index, uuid, bus, name, total, used, free] = fields.as_slice() else {
            return None;
        };
        let index: u32 = index.parse().ok()?;
        if !uuid.starts_with("GPU-") || uuid.len() > 64 || bus.is_empty() || name.is_empty() {
            return None;
        }
        if !indexes.insert(index) || !uuids.insert(uuid.to_string()) {
            return None;
        }
        let memory = match (mib(total).ok()?, mib(used).ok()?, mib(free).ok()?) {
            (None, None, None) => None,
            (Some(total_bytes), Some(used_bytes), Some(free_bytes)) => {
                if total_bytes == 0
                    || used_bytes.checked_add(free_bytes)? > total_bytes.checked_add(SLACK)?
                {
                    return None;
                }
                Some(GpuMemory {
                    total_bytes,
                    used_bytes,
                    free_bytes,
                })
            }
            _ => return None,
        };
        devices.push(GpuDevice {
            index,
            uuid: uuid.to_string(),
            pci_bus_id: bus.to_string(),
            name: name.to_string(),
            memory,
        });
    }
    devices.sort_by_key(|d| d.index);
    Some(GpuSample {
        devices,
        sampled_at_ms,
    })
}

/// The host shape a reading describes (design §1). Mixed integrated and
/// discrete devices are refused rather than guessed, and so is a reading that
/// never came: [`GpuObservation::Failed`] is not a host with no GPU. Only an
/// answer ([`GpuObservation::Sample`]) or the absence of `nvidia-smi`
/// ([`GpuObservation::NoNvidia`]) says what the machine is.
pub fn shape(observation: &GpuObservation) -> Result<HostShape, GpuShapeError> {
    let sample = match observation {
        GpuObservation::Failed | GpuObservation::NotRunnable => {
            return Err(GpuShapeError::Unobserved)
        }
        GpuObservation::NoNvidia => return Ok(HostShape::NoGpu),
        GpuObservation::Sample(sample) => sample,
    };
    if sample.devices.is_empty() {
        return Ok(HostShape::NoGpu);
    }
    let integrated = sample.devices.iter().filter(|d| d.memory.is_none()).count();
    match integrated {
        0 => Ok(HostShape::Discrete(sample.devices.clone())),
        n if n == sample.devices.len() => Ok(HostShape::Unified),
        _ => Err(GpuShapeError::MixedTopology),
    }
}

/// The nvidia-smi index a `gpuN` device id names, the id standalone publishes
/// each discrete device under. `None` for any other id: such a device has no
/// source, so its domain stays unobserved rather than read from a guess.
pub fn device_index(device_id: &str) -> Option<u32> {
    device_id
        .strip_prefix("gpu")
        .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))?
        .parse()
        .ok()
}

/// The fixed locations `nvidia-smi` is looked for at first.
pub const NVIDIA_SMI_PATHS: [&str; 2] = ["/usr/bin/nvidia-smi", "/bin/nvidia-smi"];

/// Where `nvidia-smi` is, as far as this process can tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NvidiaSmi {
    /// The first candidate this process can run.
    Found(PathBuf),
    /// A candidate exists, or its metadata cannot be read, but none can be run
    /// by this user (no execute permission for it, a permission error on its
    /// directory). Different from [`NvidiaSmi::Absent`]: the tool is there, and
    /// only this process's view of it failed.
    NotRunnable,
    /// No candidate exists.
    Absent,
}

/// SPEC §7.2 / T26: where `nvidia-smi` is. The fixed system paths first, then
/// each directory on this process's `PATH`, so a container image that puts
/// the NVIDIA tools elsewhere (`/usr/local/nvidia/bin`, a toolkit prefix) is
/// still observed. Each run stays bounded by [`BOUND`].
pub fn lookup_nvidia_smi() -> NvidiaSmi {
    locate_nvidia_smi(&NVIDIA_SMI_PATHS, std::env::var_os("PATH").as_deref())
}

/// The runnable `nvidia-smi`, if there is one.
pub fn nvidia_smi() -> Option<PathBuf> {
    match lookup_nvidia_smi() {
        NvidiaSmi::Found(path) => Some(path),
        NvidiaSmi::NotRunnable | NvidiaSmi::Absent => None,
    }
}

/// [`lookup_nvidia_smi`] with explicit inputs: the first runnable file among
/// `fixed`, then `nvidia-smi` in each absolute directory of `path`. A relative
/// entry is skipped: it names the working directory, not a tool location. A
/// candidate that exists but cannot be run (or whose metadata cannot be read
/// for another reason than not existing) is [`NvidiaSmi::NotRunnable`] unless
/// a later candidate can be run.
pub fn locate_nvidia_smi(fixed: &[&str], path: Option<&OsStr>) -> NvidiaSmi {
    let on_path = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("nvidia-smi"));
    let mut seen_unrunnable = false;
    for candidate in fixed.iter().map(PathBuf::from).chain(on_path) {
        match classify(&candidate) {
            Candidate::Runnable => return NvidiaSmi::Found(candidate),
            Candidate::NotRunnable => seen_unrunnable = true,
            Candidate::Missing => {}
        }
    }
    if seen_unrunnable {
        NvidiaSmi::NotRunnable
    } else {
        NvidiaSmi::Absent
    }
}

enum Candidate {
    Runnable,
    NotRunnable,
    Missing,
}

fn classify(path: &Path) -> Candidate {
    use std::os::unix::ffi::OsStrExt;
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {
            let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                return Candidate::Missing;
            };
            // SAFETY: `c_path` is a valid NUL-terminated string for the call.
            if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } == 0 {
                Candidate::Runnable
            } else {
                Candidate::NotRunnable
            }
        }
        Ok(_) => Candidate::Missing,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ENOTDIR) =>
        {
            Candidate::Missing
        }
        Err(_) => Candidate::NotRunnable,
    }
}

/// Test-only, never a user setting: the environment variable the `keystone`
/// integration tests set on every process they spawn, so a role samples a
/// stated GPU reading instead of running this machine's `nvidia-smi`. Its
/// value is what `nvidia-smi --query-gpu=index,uuid,pci.bus_id,name,memory.total,
/// memory.used,memory.free --format=csv,noheader,nounits` would print; empty
/// is a machine with no GPU. SPEC §7.2: a discrete card's free memory gates
/// admission, so a binary test failed `insufficient_device_memory` whenever
/// another program held the suite machine's GPU (found 2026-10-21 on the
/// laptop: 1.9 GiB of 16 free). Only debug builds (the test profile) read it;
/// a release build compiles the read out and ignores the variable. A
/// malformed value is a failed sample, never a fallback to the real one.
pub const TEST_PINNED_GPU_ENV: &str = "KEYSTONE_TEST_PINNED_GPU";

/// Whether this process samples [`TEST_PINNED_GPU_ENV`] instead of the
/// machine's GPUs. Always `false` in a release build.
pub fn gpu_pinned() -> bool {
    cfg!(debug_assertions) && std::env::var_os(TEST_PINNED_GPU_ENV).is_some()
}

/// The live sample; `None` on any failure (no binary, timeout, bad output).
/// A runtime reading: a failure leaves the device unobserved, which closes
/// admission there. A boot decision uses [`observe_within`], which tells a
/// missing `nvidia-smi` from a failed one.
pub fn sample() -> Option<GpuSample> {
    #[cfg(debug_assertions)]
    if let Some(pinned) = pinned_reading() {
        return pinned;
    }
    read_sample(&nvidia_smi()?, BOUND)
}

/// The live reading, classified: no executable is [`GpuObservation::NoNvidia`];
/// an executable that failed, timed out, or printed no device is
/// [`GpuObservation::Failed`]. Each run is bounded by `bound`.
pub fn observe_within(bound: Duration) -> GpuObservation {
    #[cfg(debug_assertions)]
    if let Some(pinned) = pinned_reading() {
        return pinned.map_or(GpuObservation::Failed, GpuObservation::Sample);
    }
    match lookup_nvidia_smi() {
        NvidiaSmi::Found(program) => observe_program(&program, bound),
        NvidiaSmi::NotRunnable => GpuObservation::NotRunnable,
        NvidiaSmi::Absent => GpuObservation::NoNvidia,
    }
}

/// [`observe_within`] for an executable known to exist.
pub fn observe_program(program: &Path, bound: Duration) -> GpuObservation {
    match run_bounded(program, &[QUERY, "--format=csv,noheader,nounits"], bound) {
        Err(RunFailure::NotRunnable) => GpuObservation::NotRunnable,
        Err(RunFailure::Failed) => GpuObservation::Failed,
        Ok(text) => match now_ms().and_then(|now| parse_query_gpu(&text, now)) {
            // Exit 0 with no device row says nothing about the hardware.
            Some(sample) if !sample.devices.is_empty() => GpuObservation::Sample(sample),
            _ => GpuObservation::Failed,
        },
    }
}

/// The boot reading production uses ([`BOOT_RUN_BOUND`] per attempt).
pub fn observe_for_boot() -> GpuObservation {
    observe_within(BOOT_RUN_BOUND)
}

fn now_ms() -> Option<i64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(now.as_millis()).ok()
}

/// The test-pinned reading ([`TEST_PINNED_GPU_ENV`]): `None` when the process
/// pins nothing, else the parsed value (`Some(None)` for a malformed one).
#[cfg(debug_assertions)]
fn pinned_reading() -> Option<Option<GpuSample>> {
    let pinned = std::env::var_os(TEST_PINNED_GPU_ENV)?;
    Some(
        pinned
            .to_str()
            .zip(now_ms())
            .and_then(|(text, now)| parse_query_gpu(text, now)),
    )
}

/// One bounded `nvidia-smi` run, parsed; `None` on any failure.
fn read_sample(program: &Path, bound: Duration) -> Option<GpuSample> {
    let text = run_bounded(program, &[QUERY, "--format=csv,noheader,nounits"], bound).ok()?;
    parse_query_gpu(&text, now_ms()?)
}

/// Why a bounded run gave no output.
#[derive(Debug, PartialEq, Eq)]
enum RunFailure {
    /// The process could not be started because this user may not execute it.
    NotRunnable,
    /// It ran (or could not be started for another reason) and gave no usable
    /// output: a timeout, a non-zero exit, unreadable or oversized output.
    Failed,
}

/// What one non-blocking read of the program's output found.
enum Drain {
    /// The pipe is empty for now; a writer may still hold it.
    Pending,
    /// End of file: every writer has closed it.
    Eof,
    /// More than [`MAX_OUTPUT`] bytes.
    Oversize,
    /// A read failed for another reason than being empty or interrupted.
    Error,
}

/// Run `program` with a cleared environment, stdin closed and stderr
/// discarded, bounded end to end by `bound`. A run is accepted only if it exits
/// successfully **and** its output reached end of file by the deadline: a
/// wrapper that exits while a helper still holds the pipe has not finished
/// writing, and a partial list must never stand for the whole machine. So the
/// output is read without blocking while the process is polled, no thread is
/// spawned, and a run that is not complete by `bound` is a failure, as is
/// output past [`MAX_OUTPUT`] or a read error (both at once). An overrunning
/// or failing run is killed through its own `Child` handle, and its reaping is
/// waited for only briefly. A non-zero exit gives no output, whatever it
/// printed.
fn run_bounded(
    program: impl AsRef<OsStr>,
    args: &[&str],
    bound: Duration,
) -> Result<String, RunFailure> {
    use std::os::fd::AsRawFd;
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::PermissionDenied => RunFailure::NotRunnable,
            _ if error.raw_os_error() == Some(libc::ENOEXEC) => RunFailure::NotRunnable,
            _ => RunFailure::Failed,
        })?;
    let deadline = Instant::now() + bound;
    // Kill the child this call spawned, and give its reaping a moment.
    let abandon = |child: &mut std::process::Child| {
        let _ = child.kill();
        let reaping = Instant::now() + Duration::from_secs(1);
        while child.try_wait().ok().flatten().is_none() && Instant::now() < reaping {
            std::thread::sleep(Duration::from_millis(10));
        }
        Err(RunFailure::Failed)
    };
    let Some(mut stdout) = child.stdout.take() else {
        return abandon(&mut child);
    };
    // SAFETY: `fcntl` on a descriptor this call owns, with flags it just read.
    let nonblocking = unsafe {
        let fd = stdout.as_raw_fd();
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0
    };
    if !nonblocking {
        return abandon(&mut child);
    }
    let mut output = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut drain = |stdout: &mut std::process::ChildStdout| loop {
        // The deadline holds inside the read loop too, interrupted reads
        // included.
        if Instant::now() >= deadline {
            return Drain::Error;
        }
        match stdout.read(&mut chunk) {
            Ok(0) => return Drain::Eof,
            Ok(count) => {
                if output.len() + count > MAX_OUTPUT {
                    return Drain::Oversize;
                }
                output.extend_from_slice(&chunk[..count]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Drain::Pending,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return Drain::Error,
        }
    };
    let (mut eof, mut status) = (false, None);
    loop {
        if !eof {
            match drain(&mut stdout) {
                Drain::Eof => eof = true,
                Drain::Pending => {}
                Drain::Oversize | Drain::Error => return abandon(&mut child),
            }
        }
        if status.is_none() {
            match child.try_wait() {
                Ok(exited) => status = exited,
                Err(_) => return abandon(&mut child),
            }
        }
        if eof && status.is_some() {
            // Complete, and only in time: a run that finished after its bound
            // is not accepted.
            if Instant::now() >= deadline {
                return abandon(&mut child);
            }
            break;
        }
        if Instant::now() >= deadline {
            return abandon(&mut child);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if !status.is_some_and(|status| status.success()) {
        return Err(RunFailure::Failed);
    }
    String::from_utf8(output).map_err(|_| RunFailure::Failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: i64 = 1 << 20;

    // T26: preserve product identity; downstream publication filters unsafe names.
    #[test]
    fn device_names_are_not_replaced_with_invented_products() {
        for name in ["bad\u{202e}name", "bad\u{1b}name", &"x".repeat(257)] {
            let row = format!("0, GPU-fixture, 00000000:01:00.0, {name}, 100, 20, 80\n");
            let sample = parse_query_gpu(&row, 1000).unwrap();
            let device = &sample.devices[0];
            assert_eq!(device.name, name);
            assert_eq!(device.memory.as_ref().unwrap().free_bytes, 80 * MIB);
        }
        assert!(
            parse_query_gpu("0, GPU-fixture, 00000000:01:00.0, , 100, 20, 80\n", 1000).is_none()
        );
    }

    // T26: a discrete card reports its own memory in MiB.
    #[test]
    fn a_discrete_row_is_parsed_in_bytes() {
        let text = "0, GPU-11111111-2222-3333-4444-555555555555, 00000000:01:00.0, NVIDIA Discrete GPU, 16376, 1500, 14876\n";
        let sample = parse_query_gpu(text, 1_000).expect("valid row");
        let device = &sample.devices[0];
        assert_eq!(device.index, 0);
        assert_eq!(device.pci_bus_id, "00000000:01:00.0");
        let memory = device.memory.as_ref().expect("discrete");
        assert_eq!(memory.total_bytes, 16376 * MIB);
        assert_eq!(memory.used_bytes, 1500 * MIB);
        assert_eq!(memory.free_bytes, 14876 * MIB);
        assert_eq!(
            shape(&GpuObservation::Sample(sample.clone())).unwrap(),
            HostShape::Discrete(sample.devices.clone())
        );
    }

    // T26: an integrated device (GB10) has no memory of its own.
    #[test]
    fn an_integrated_row_is_unified() {
        let text = "0, GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee, 0000000F:01:00.0, NVIDIA GB10, [N/A], [N/A], [N/A]\n";
        let sample = parse_query_gpu(text, 1).expect("valid row");
        assert!(sample.devices[0].memory.is_none());
        assert_eq!(
            shape(&GpuObservation::Sample(sample)).unwrap(),
            HostShape::Unified
        );
        let unsupported = text.replace("[N/A]", "[Not Supported]");
        assert!(parse_query_gpu(&unsupported, 1).unwrap().devices[0]
            .memory
            .is_none());
    }

    #[test]
    fn no_nvidia_or_no_device_is_no_gpu() {
        assert_eq!(shape(&GpuObservation::NoNvidia).unwrap(), HostShape::NoGpu);
        assert_eq!(
            shape(&GpuObservation::Sample(parse_query_gpu("", 1).unwrap())).unwrap(),
            HostShape::NoGpu
        );
    }

    // A tool that is there but gave no reading is not a host with no GPU: it
    // has no shape at all (issue 384).
    #[test]
    fn a_reading_that_never_came_has_no_shape() {
        for unread in [GpuObservation::Failed, GpuObservation::NotRunnable] {
            assert_eq!(shape(&unread), Err(GpuShapeError::Unobserved));
        }
    }

    // T26: mixed integrated and discrete devices are refused, never guessed.
    #[test]
    fn mixed_topology_is_refused() {
        let text = "0, GPU-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee, 0000000F:01:00.0, NVIDIA GB10, [N/A], [N/A], [N/A]\n\
                    1, GPU-11111111-2222-3333-4444-555555555555, 00000000:01:00.0, RTX, 16376, 0, 16376\n";
        let sample = parse_query_gpu(text, 1).unwrap();
        assert_eq!(
            shape(&GpuObservation::Sample(sample)),
            Err(GpuShapeError::MixedTopology)
        );
    }

    // T26: a collector that overruns its bound is killed and yields nothing.
    #[test]
    fn a_timed_out_run_yields_nothing() {
        let started = Instant::now();
        assert!(run_bounded("/bin/sleep", &["5"], Duration::from_millis(200)).is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    // T26: a failing collector yields nothing; a clean one yields its output.
    #[test]
    fn a_bounded_run_reports_only_success() {
        assert!(run_bounded("/bin/false", &[], BOUND).is_err());
        assert!(run_bounded("/nonexistent/nvidia-smi", &[], BOUND).is_err());
        assert_eq!(
            run_bounded("/bin/echo", &["ok"], BOUND).as_deref(),
            Ok("ok\n")
        );
    }

    // T26: a container image may install `nvidia-smi` off the fixed paths; it
    // is found on PATH, after the fixed paths, and only as an executable file
    // in an absolute directory.
    #[test]
    fn nvidia_smi_is_found_on_path_after_the_fixed_paths() {
        use std::os::unix::fs::PermissionsExt;
        let tool = |dir: &Path, mode: u32| {
            let path = dir.join("nvidia-smi");
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        let toolkit = tempfile::tempdir().unwrap();
        let found = tool(toolkit.path(), 0o755);
        let plain = tempfile::tempdir().unwrap();
        tool(plain.path(), 0o644);
        let none = ["/nonexistent/nvidia-smi"];
        let path = std::env::join_paths([
            Path::new("relative"),
            plain.path(),
            Path::new("/nonexistent"),
            toolkit.path(),
        ])
        .unwrap();
        // The 0o644 file earlier on the path is there but not runnable; the
        // runnable one after it still wins.
        assert_eq!(
            locate_nvidia_smi(&none, Some(&path)),
            NvidiaSmi::Found(found)
        );
        assert_eq!(locate_nvidia_smi(&none, None), NvidiaSmi::Absent);
        // A fixed path wins over PATH.
        let fixed = tempfile::tempdir().unwrap();
        let first = tool(fixed.path(), 0o755);
        let fixed_path = first.to_str().unwrap();
        assert_eq!(
            locate_nvidia_smi(&[fixed_path], Some(&path)),
            NvidiaSmi::Found(first)
        );
    }

    #[test]
    fn a_device_index_is_read_only_from_a_gpu_id() {
        assert_eq!(device_index("gpu0"), Some(0));
        assert_eq!(device_index("gpu12"), Some(12));
        for other in ["gpu", "gpu-1", "gpu+1", "GPU0", "npu0", "gpu0a", ""] {
            assert_eq!(device_index(other), None, "{other}");
        }
    }

    #[test]
    fn the_error_code_is_stable() {
        assert_eq!(
            GpuShapeError::MixedTopology.code(),
            "unsupported_gpu_topology"
        );
        assert_eq!(GpuShapeError::Unobserved.code(), "device_unobserved");
    }

    // Optional: on a host with a GPU the live sample must parse and shape.
    #[test]
    fn a_live_sample_when_present_has_a_shape() {
        if let Some(sample) = sample() {
            assert!(shape(&GpuObservation::Sample(sample)).is_ok());
        }
    }

    // T29: anything malformed invalidates the whole sample.
    #[test]
    fn malformed_samples_are_refused() {
        let good =
            "0, GPU-11111111-2222-3333-4444-555555555555, 00000000:01:00.0, RTX, 16376, 0, 16376\n";
        for bad in [
            "0, GPU-x, 00000000:01:00.0, RTX, 16376, 0\n".to_string(), // 6 fields
            good.replace("16376, 0, 16376", "16376, 9000, 9000"),      // used+free > total
            good.replace("0, GPU", "x, GPU"),                          // index
            good.replace("16376, 0", "-1, 0"),                         // negative
            format!("{good}{good}"),                                   // duplicate
            "a".repeat(70_000),                                        // oversized
        ] {
            assert!(parse_query_gpu(&bad, 1).is_none(), "refused: {bad:.60}");
        }
    }

    // T33 T26: reading the cached sample never waits on the collector. A
    // collector that hangs past the heartbeat period is not waited for: the
    // reading is unobserved until a sample lands, and a sample that stops
    // being refreshed ages out to unobserved rather than standing.
    #[test]
    fn a_hung_collector_never_blocks_a_reading() {
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let row = "0, GPU-11111111-2222-3333-4444-555555555555, 00000000:01:00.0, RTX, 16376, 1500, 14876\n";
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let cache = CachedGpuSampler::with_bounds(
            Arc::new(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // Blocks until the test releases it, far past a heartbeat.
                gate.lock().unwrap().recv().ok()?;
                parse_query_gpu(row, 1_000)
            }),
            Duration::from_millis(50),
            Duration::from_millis(400),
        );
        let started = Instant::now();
        assert!(cache.current().is_none(), "nothing sampled yet");
        std::thread::sleep(Duration::from_millis(300));
        assert!(cache.current().is_none(), "still hung: unobserved");
        // The collector is hung until released: a reading that waited on it
        // would never return. The bound is only for a slow runner.
        assert!(started.elapsed() < Duration::from_secs(3));
        // One collector at a time, however often it is asked.
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = cache.current();
        while seen.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            seen = cache.current();
        }
        assert_eq!(seen.expect("the sample lands").devices.len(), 1);
        // The next refresh hangs; the landed sample ages out.
        std::thread::sleep(Duration::from_millis(500));
        let asked = Instant::now();
        assert!(cache.current().is_none(), "a stale sample is unobserved");
        assert!(asked.elapsed() < Duration::from_secs(1));
        release.send(()).unwrap();
    }

    // T26: a failed sample reports unobserved at once, not the one before it.
    #[test]
    fn a_failed_sample_replaces_the_last_reading() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let row = "0, GPU-11111111-2222-3333-4444-555555555555, 00000000:01:00.0, RTX, 16376, 1500, 14876\n";
        let fail = Arc::new(AtomicBool::new(false));
        let failing = fail.clone();
        let cache = CachedGpuSampler::with_bounds(
            Arc::new(move || {
                (!failing.load(Ordering::SeqCst))
                    .then(|| parse_query_gpu(row, 1_000))
                    .flatten()
            }),
            Duration::from_millis(20),
            Duration::from_secs(60),
        );
        let until = |want: bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while cache.current().is_some() != want {
                assert!(Instant::now() < deadline, "never became {want}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        until(true);
        fail.store(true, Ordering::SeqCst);
        until(false);
    }

    // T26 T16: a launch check reads the card as it is now. A cached sample
    // taken while a victim still held its memory is not what admits or
    // refuses the launch that victim's release made room for; the fresh
    // sample also becomes the cached reading.
    #[test]
    fn a_fresh_sample_is_taken_now_and_cached() {
        use std::sync::atomic::{AtomicI64, Ordering};
        let used = Arc::new(AtomicI64::new(9_516));
        let reading = used.clone();
        let cache = CachedGpuSampler::with_bounds(
            Arc::new(move || {
                let used = reading.load(Ordering::SeqCst);
                parse_query_gpu(
                    &format!(
                        "0, GPU-11111111-2222-3333-4444-555555555555, 00000000:01:00.0, RTX, 16376, {used}, {}\n",
                        16376 - used
                    ),
                    1_000,
                )
            }),
            Duration::from_secs(60),
            Duration::from_secs(60),
        );
        let free = |sample: Option<GpuSample>| {
            sample.expect("sampled").devices[0]
                .memory
                .as_ref()
                .unwrap()
                .free_bytes
        };
        assert_eq!(free(cache.fresh()), (16376 - 9_516) * MIB);
        // The victim parks: the cache would still report it for a minute.
        used.store(1024, Ordering::SeqCst);
        assert_eq!(free(cache.current()), (16376 - 9_516) * MIB);
        assert_eq!(free(cache.fresh()), (16376 - 1024) * MIB);
        assert_eq!(free(cache.current()), (16376 - 1024) * MIB);
        // A failed collector is unobserved, never the reading before it.
        let failing = CachedGpuSampler::new(Arc::new(|| None));
        assert!(failing.fresh().is_none());
    }

    /// A fake `nvidia-smi`: a script that runs `body`, executable once the
    /// kernel agrees (a script another thread's fork still holds open for
    /// writing is `ETXTBSY` until that child execs). The readiness probe runs
    /// the script with `--probe`, which every body answers at once, so it never
    /// waits on the body itself.
    fn fake_smi(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("nvidia-smi");
        std::fs::write(
            &path,
            format!("#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\n{body}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..500 {
            match Command::new(&path)
                .arg("--probe")
                .stdout(Stdio::null())
                .status()
            {
                Err(error) if error.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                _ => break,
            }
        }
        path
    }

    const ROW: &str =
        "0, GPU-11111111-2222-3333-4444-555555555555, 00000000:01:00.0, RTX, 16376, 1500, 14876";

    // Issue 384: an `nvidia-smi` that answers is a sample. One that exits
    // non-zero (including status 6 and 9 with "No devices were found", which a
    // card that is not ready prints too), prints nothing, or prints rubbish is
    // a failed reading, never a valid zero-device observation.
    #[test]
    fn an_executable_that_does_not_answer_is_failed_not_absent() {
        let dir = tempfile::tempdir().unwrap();
        let good = fake_smi(dir.path(), &format!("echo '{ROW}'"));
        let observation = observe_program(&good, Duration::from_secs(30));
        assert!(matches!(&observation, GpuObservation::Sample(s) if s.devices.len() == 1));
        for (what, body) in [
            ("exits 9", "echo 'No devices were found'; exit 9"),
            ("exits 6", "echo 'No devices were found'; exit 6"),
            ("prints nothing", "exit 0"),
            (
                "prints the message with exit 0",
                "echo 'No devices were found'",
            ),
            ("prints a half row", "echo '0, GPU-1, 00000000:01:00.0'"),
        ] {
            let failing = fake_smi(dir.path(), body);
            assert_eq!(
                observe_program(&failing, Duration::from_secs(30)),
                GpuObservation::Failed,
                "{what}"
            );
        }
    }

    /// A second device row, for a list that must not be cut in half.
    const ROW_TWO: &str =
        "1, GPU-66666666-7777-8888-9999-000000000000, 00000000:02:00.0, RTX, 16376, 1500, 14876";

    // Issue 384: a run is complete or it is a failure. It is bounded end to end
    // and spawns no thread; a program that never exits is killed at its bound;
    // one that writes more than a pipe holds is read as it writes, and more
    // than the output limit fails at once; and a wrapper that exits while a
    // helper still holds its output is not accepted at the moment it exits: the
    // output counts only once it reached end of file, or the run is a failure.
    // A partial list would otherwise stand for the whole machine.
    #[test]
    fn a_run_is_complete_or_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let hung = fake_smi(dir.path(), "exec sleep 30");
        let started = Instant::now();
        assert_eq!(
            observe_program(&hung, Duration::from_millis(300)),
            GpuObservation::Failed
        );
        assert!(started.elapsed() < Duration::from_secs(20));

        let flood = fake_smi(
            dir.path(),
            "i=0; while [ $i -lt 3000 ]; do \
             echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; i=$((i+1)); done",
        );
        let started = Instant::now();
        assert_eq!(
            observe_program(&flood, Duration::from_secs(30)),
            GpuObservation::Failed,
            "more than the output limit is refused at once, not waited for"
        );
        assert!(started.elapsed() < Duration::from_secs(20));

        // The wrapper exits at once with the first device; a helper that keeps
        // the output open writes the second one a moment later. Complete by
        // the deadline: both devices, the whole machine.
        let slow_helper = fake_smi(
            dir.path(),
            &format!("echo '{ROW}'; (sleep 0.3; echo '{ROW_TWO}') &\nexit 0"),
        );
        match observe_program(&slow_helper, Duration::from_secs(30)) {
            GpuObservation::Sample(sample) => assert_eq!(sample.devices.len(), 2),
            other => panic!("{other:?}"),
        }

        // The helper still holds the output at the deadline: the first device
        // alone is a partial list, and a failure, never a one-card machine.
        let partial = fake_smi(
            dir.path(),
            &format!("echo '{ROW}'; (sleep 3; echo '{ROW_TWO}') &\nexit 0"),
        );
        let started = Instant::now();
        assert_eq!(
            observe_program(&partial, Duration::from_millis(500)),
            GpuObservation::Failed
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        // The same for output that is complete but never closed.
        let open = fake_smi(dir.path(), &format!("echo '{ROW}'; sleep 3 &\nexit 0"));
        assert_eq!(
            observe_program(&open, Duration::from_millis(500)),
            GpuObservation::Failed
        );
    }

    // Issue 384: the lookup tells a tool that is not there from one that is
    // there and cannot be run, so a change in what this process can see never
    // reads as a card that went away.
    #[test]
    fn lookup_separates_absent_from_not_runnable() {
        use std::os::unix::fs::PermissionsExt;
        let none = &["/nonexistent/nvidia-smi"];
        let empty = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([empty.path()]).unwrap();
        assert_eq!(locate_nvidia_smi(none, Some(&path)), NvidiaSmi::Absent);
        assert_eq!(locate_nvidia_smi(none, None), NvidiaSmi::Absent);

        let dir = tempfile::tempdir().unwrap();
        let tool = fake_smi(dir.path(), "exit 1");
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(
            locate_nvidia_smi(none, Some(&path)),
            NvidiaSmi::Found(tool.clone())
        );
        // A file with no execute bit is there but not runnable.
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(locate_nvidia_smi(none, Some(&path)), NvidiaSmi::NotRunnable);
        // A runnable one later on the path still wins.
        let other = tempfile::tempdir().unwrap();
        let runnable = fake_smi(other.path(), "exit 1");
        let both = std::env::join_paths([dir.path(), other.path()]).unwrap();
        assert_eq!(
            locate_nvidia_smi(none, Some(&both)),
            NvidiaSmi::Found(runnable)
        );
        // A directory of that name is no tool.
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join("nvidia-smi")).unwrap();
        let path = std::env::join_paths([directory.path()]).unwrap();
        assert_eq!(locate_nvidia_smi(none, Some(&path)), NvidiaSmi::Absent);
        // A file that cannot be started is not runnable, and not a failed run.
        let broken = tempfile::tempdir().unwrap();
        let program = broken.path().join("nvidia-smi");
        std::fs::write(&program, "not a program").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            observe_program(&program, Duration::from_secs(30)),
            GpuObservation::NotRunnable
        );
    }

    /// An observer that answers `answers` in order, then repeats its last
    /// answer; each call also advances `clock` by `taking`.
    fn sequence(
        answers: Vec<GpuObservation>,
        clock: Arc<ManualClock>,
        taking: Duration,
    ) -> (Arc<GpuObserver>, Arc<Mutex<usize>>) {
        let calls = Arc::new(Mutex::new(0));
        let counted = calls.clone();
        let observer: Arc<GpuObserver> = Arc::new(move || {
            let mut calls = counted.lock().unwrap();
            let answer = answers[(*calls).min(answers.len() - 1)].clone();
            *calls += 1;
            clock.advance(taking);
            answer
        });
        (observer, calls)
    }

    fn card() -> GpuObservation {
        GpuObservation::Sample(parse_query_gpu(ROW, 1).unwrap())
    }

    // Issue 384: a card that answers on the third try is a normal start, and
    // the retry stops at the first answer. No real time passes.
    #[test]
    fn boot_retries_until_the_first_answer() {
        let clock = Arc::new(ManualClock::default());
        let (observer, calls) = sequence(
            vec![GpuObservation::Failed, GpuObservation::Failed, card()],
            clock.clone(),
            Duration::from_secs(2),
        );
        assert_eq!(
            observe_at_boot_with(observer.as_ref(), BootRetry::BOOT, clock.as_ref()),
            card()
        );
        assert_eq!(*calls.lock().unwrap(), 3);
        // Two failed attempts of 2 s and two pauses of 1 s.
        assert_eq!(clock.elapsed(), Duration::from_secs(2 * 3 + 2));
    }

    // Issue 384: a reading that waiting cannot change is returned at once: an
    // answer, no tool, and a tool that cannot be run are each asked once.
    #[test]
    fn boot_does_not_wait_for_what_waiting_cannot_change() {
        for answer in [
            card(),
            GpuObservation::NoNvidia,
            GpuObservation::NotRunnable,
        ] {
            let clock = Arc::new(ManualClock::default());
            let (observer, calls) = sequence(vec![answer.clone()], clock.clone(), Duration::ZERO);
            assert_eq!(
                observe_at_boot_with(observer.as_ref(), BootRetry::BOOT, clock.as_ref()),
                answer
            );
            assert_eq!(*calls.lock().unwrap(), 1);
            assert_eq!(clock.elapsed(), Duration::ZERO, "no sleep");
        }
    }

    // Issue 384: a tool that never answers is asked until the window is spent,
    // then reported failed. No attempt starts after the window, so the whole
    // wait is the window plus one attempt's bound.
    #[test]
    fn boot_gives_up_when_the_window_is_spent() {
        let clock = Arc::new(ManualClock::default());
        let (observer, calls) = sequence(
            vec![GpuObservation::Failed],
            clock.clone(),
            Duration::from_secs(10),
        );
        assert_eq!(
            observe_at_boot_with(observer.as_ref(), BootRetry::BOOT, clock.as_ref()),
            GpuObservation::Failed
        );
        // 10 s attempts and 1 s pauses: attempts start at 0, 11, 22 and 33 s
        // is past the 30 s window, so the third is the last.
        assert_eq!(*calls.lock().unwrap(), 3);
        assert!(clock.elapsed() <= BOOT_RETRY_WINDOW + BOOT_RUN_BOUND);

        let clock = Arc::new(ManualClock::default());
        let (observer, calls) =
            sequence(vec![GpuObservation::Failed], clock.clone(), Duration::ZERO);
        assert_eq!(
            observe_at_boot_with(observer.as_ref(), BootRetry::ONCE, clock.as_ref()),
            GpuObservation::Failed
        );
        assert_eq!(*calls.lock().unwrap(), 1);
    }
}
