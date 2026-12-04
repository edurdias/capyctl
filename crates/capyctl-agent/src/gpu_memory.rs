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
/// The three outcomes are different facts and must never be folded into one:
/// an answer, the absence of the tool that answers, and a tool that is there
/// but did not answer. Only the first two say anything about the hardware.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuObservation {
    /// `nvidia-smi` answered. A real run answers with at least one device; a
    /// pinned test reading ([`TEST_PINNED_GPU_ENV`]) may state none.
    Sample(GpuSample),
    /// There is no `nvidia-smi` executable on this machine: the machine has no
    /// NVIDIA driver to ask, which is a valid answer for a CPU-only host.
    NoNvidia,
    /// `nvidia-smi` is there but failed, overran its bound, or printed nothing
    /// usable (empty or malformed). Nothing is known about the hardware.
    Failed,
}

impl GpuObservation {
    /// The sample, when the tool answered.
    pub fn sample(&self) -> Option<&GpuSample> {
        match self {
            Self::Sample(sample) => Some(sample),
            Self::NoNvidia | Self::Failed => None,
        }
    }

    pub fn into_sample(self) -> Option<GpuSample> {
        match self {
            Self::Sample(sample) => Some(sample),
            Self::NoNvidia | Self::Failed => None,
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
        "device_unobserved: nvidia-smi is installed but gave no usable GPU reading (it failed, \
         timed out or printed nothing valid, even after retrying), so this machine's GPU shape \
         is not known; nothing was generated or changed from a guess. Make `nvidia-smi` answer \
         (check the NVIDIA driver), then start again"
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

/// Longest a role waits, at boot, for a present `nvidia-smi` to answer: no
/// new attempt starts after this. A service started at boot races the driver
/// (module load, persistence daemon), and a card is usually answering within
/// seconds; half a minute covers a slow one. It is short enough that a
/// machine whose tool is simply broken is reported promptly, and the packaged
/// units restart a role that refuses with `device_unobserved` (exit 4), so a
/// card that takes longer is picked up by the next start.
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

/// Read the GPUs for a boot decision: ask until `observe` answers (a sample, or
/// no `nvidia-smi` at all) or the retry window is spent, and stop at the first
/// answer, so a healthy start never waits. Blocking: callers run it off the
/// async threads. Returns [`GpuObservation::Failed`] only when every attempt
/// failed.
pub fn observe_at_boot(observe: &GpuObserver, retry: BootRetry) -> GpuObservation {
    let deadline = Instant::now() + retry.window;
    loop {
        let observation = observe();
        if observation != GpuObservation::Failed || Instant::now() + retry.pause >= deadline {
            return observation;
        }
        std::thread::sleep(retry.pause);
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
                .name("capyctl-gpu-memory".into())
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
            .name("capyctl-gpu-memory-now".into())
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
        GpuObservation::Failed => return Err(GpuShapeError::Unobserved),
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

/// SPEC §7.2 / T26: where `nvidia-smi` is. The fixed system paths first, then
/// each directory on this process's `PATH`, so a container image that puts
/// the NVIDIA tools elsewhere (`/usr/local/nvidia/bin`, a toolkit prefix) is
/// still observed. Each run stays bounded by [`BOUND`].
pub fn nvidia_smi() -> Option<PathBuf> {
    locate_nvidia_smi(&NVIDIA_SMI_PATHS, std::env::var_os("PATH").as_deref())
}

/// [`nvidia_smi`] with explicit inputs: the first executable file among
/// `fixed`, then `nvidia-smi` in each absolute directory of `path`. A relative
/// entry is skipped: it names the working directory, not a tool location.
pub fn locate_nvidia_smi(fixed: &[&str], path: Option<&OsStr>) -> Option<PathBuf> {
    let on_path = path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("nvidia-smi"));
    fixed
        .iter()
        .map(PathBuf::from)
        .chain(on_path)
        .find(|candidate| executable(candidate))
}

fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Test-only, never a user setting: the environment variable the `capyctl`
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
pub const TEST_PINNED_GPU_ENV: &str = "CAPYCTL_TEST_PINNED_GPU";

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
    let Some(program) = nvidia_smi() else {
        return GpuObservation::NoNvidia;
    };
    observe_program(&program, bound)
}

/// [`observe_within`] for an executable known to exist.
pub fn observe_program(program: &Path, bound: Duration) -> GpuObservation {
    match read_sample(program, bound) {
        // Exit 0 with no device row says nothing about the hardware.
        Some(sample) if !sample.devices.is_empty() => GpuObservation::Sample(sample),
        _ => GpuObservation::Failed,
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
    let text = run_bounded(program, &[QUERY, "--format=csv,noheader,nounits"], bound)?;
    parse_query_gpu(&text, now_ms()?)
}

/// Run `program` with a cleared environment, stdin closed and stderr
/// discarded; killed at `bound`. `None` on a failed spawn, a timeout, a
/// non-zero exit or unreadable output. Output beyond [`MAX_OUTPUT`] is kept
/// one byte over the limit so the parser refuses it.
fn run_bounded(program: impl AsRef<OsStr>, args: &[&str], bound: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + bound;
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break status,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let mut text = String::new();
    child
        .stdout
        .take()?
        .take(MAX_OUTPUT as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    if !status.success() {
        return None;
    }
    Some(text)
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
    fn a_failed_reading_has_no_shape() {
        assert_eq!(
            shape(&GpuObservation::Failed),
            Err(GpuShapeError::Unobserved)
        );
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
        assert!(run_bounded("/bin/sleep", &["5"], Duration::from_millis(200)).is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    // T26: a failing collector yields nothing; a clean one yields its output.
    #[test]
    fn a_bounded_run_reports_only_success() {
        assert!(run_bounded("/bin/false", &[], BOUND).is_none());
        assert!(run_bounded("/nonexistent/nvidia-smi", &[], BOUND).is_none());
        assert_eq!(
            run_bounded("/bin/echo", &["ok"], BOUND).as_deref(),
            Some("ok\n")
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
        assert_eq!(locate_nvidia_smi(&none, Some(&path)), Some(found));
        assert_eq!(locate_nvidia_smi(&none, None), None);
        // A fixed path wins over PATH.
        let fixed = tempfile::tempdir().unwrap();
        let first = tool(fixed.path(), 0o755);
        let fixed_path = first.to_str().unwrap();
        assert_eq!(locate_nvidia_smi(&[fixed_path], Some(&path)), Some(first));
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
    /// writing is `ETXTBSY` until that child execs).
    fn fake_smi(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("nvidia-smi");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..200 {
            match Command::new(&path).stdout(Stdio::null()).status() {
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

    // Issue 384: an `nvidia-smi` that is there and answers is a sample; one
    // that errors, prints nothing or prints rubbish is a failed reading, not a
    // machine without a card.
    #[test]
    fn an_executable_that_does_not_answer_is_failed_not_absent() {
        let dir = tempfile::tempdir().unwrap();
        let good = fake_smi(dir.path(), &format!("echo '{ROW}'"));
        let observation = observe_program(&good, BOUND);
        assert!(matches!(&observation, GpuObservation::Sample(s) if s.devices.len() == 1));
        for (what, body) in [
            ("exits non-zero", "echo 'No devices were found'; exit 9"),
            ("prints nothing", "exit 0"),
            ("prints rubbish", "echo 'Failed to initialize NVML'"),
            ("prints a half row", "echo '0, GPU-1, 00000000:01:00.0'"),
        ] {
            let failing = fake_smi(dir.path(), body);
            assert_eq!(
                observe_program(&failing, BOUND),
                GpuObservation::Failed,
                "{what}"
            );
        }
        let hung = fake_smi(dir.path(), "exec sleep 5");
        let started = Instant::now();
        assert_eq!(
            observe_program(&hung, Duration::from_millis(200)),
            GpuObservation::Failed
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    // Issue 384: a machine with no `nvidia-smi` anywhere has no NVIDIA card to
    // ask; that is an answer, and CPU-only hosts keep working on it.
    #[test]
    fn no_executable_is_the_absence_of_a_card() {
        let empty = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([empty.path()]).unwrap();
        assert_eq!(
            locate_nvidia_smi(&["/nonexistent/nvidia-smi"], Some(&path)),
            None
        );
        // A present executable is found, and is then asked (never "absent").
        let dir = tempfile::tempdir().unwrap();
        let present = fake_smi(dir.path(), "exit 1");
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(
            locate_nvidia_smi(&["/nonexistent/nvidia-smi"], Some(&path)),
            Some(present)
        );
    }

    fn sequence(answers: Vec<GpuObservation>) -> (Arc<GpuObserver>, Arc<Mutex<usize>>) {
        let calls = Arc::new(Mutex::new(0));
        let counted = calls.clone();
        let observer: Arc<GpuObserver> = Arc::new(move || {
            let mut calls = counted.lock().unwrap();
            let answer = answers[(*calls).min(answers.len() - 1)].clone();
            *calls += 1;
            answer
        });
        (observer, calls)
    }

    fn card() -> GpuObservation {
        GpuObservation::Sample(parse_query_gpu(ROW, 1).unwrap())
    }

    const FAST: BootRetry = BootRetry {
        window: Duration::from_secs(10),
        pause: Duration::from_millis(5),
    };

    // Issue 384: a card that answers on the third try is a normal start, and
    // the retry stops at the first answer.
    #[test]
    fn boot_retries_until_the_first_answer() {
        let (observer, calls) =
            sequence(vec![GpuObservation::Failed, GpuObservation::Failed, card()]);
        assert_eq!(observe_at_boot(observer.as_ref(), FAST), card());
        assert_eq!(*calls.lock().unwrap(), 3);
        // A healthy machine is asked once.
        let (observer, calls) = sequence(vec![card()]);
        let started = Instant::now();
        assert_eq!(observe_at_boot(observer.as_ref(), BootRetry::BOOT), card());
        assert_eq!(*calls.lock().unwrap(), 1);
        assert!(started.elapsed() < Duration::from_secs(1));
        // No tool is an answer too: nothing to wait for.
        let (observer, calls) = sequence(vec![GpuObservation::NoNvidia]);
        assert_eq!(
            observe_at_boot(observer.as_ref(), BootRetry::BOOT),
            GpuObservation::NoNvidia
        );
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    // Issue 384: a tool that never answers is retried for the window and then
    // reported failed; one attempt when no retry is allowed.
    #[test]
    fn boot_gives_up_when_the_window_is_spent() {
        let (observer, calls) = sequence(vec![GpuObservation::Failed]);
        let retry = BootRetry {
            window: Duration::from_millis(100),
            pause: Duration::from_millis(10),
        };
        let started = Instant::now();
        assert_eq!(
            observe_at_boot(observer.as_ref(), retry),
            GpuObservation::Failed
        );
        assert!(*calls.lock().unwrap() > 2);
        assert!(started.elapsed() < Duration::from_secs(3));
        let (observer, calls) = sequence(vec![GpuObservation::Failed]);
        assert_eq!(
            observe_at_boot(observer.as_ref(), BootRetry::ONCE),
            GpuObservation::Failed
        );
        assert_eq!(*calls.lock().unwrap(), 1);
    }
}
