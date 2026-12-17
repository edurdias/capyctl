//! ADR 0007: the memory each GPU process on this host holds, sampled beside
//! the host's availability.
//!
//! Found live 2026-09-23 (matrix M33, host-a): a vLLM wake beside a ready
//! SGLang 14B was refused `insufficient resources` although 46 + 24 GiB fit the
//! 97 GiB limit. The host's published availability already excluded the 46 GiB
//! SGLang held, and admission charged that reservation again, so every engine
//! resident on a host was counted twice. ADR 0007 allows credit only for a
//! verified resident lower bound bound to the current runtime identity, so the
//! host reports, per process, what the driver attributes to it (GPU memory,
//! which on a unified-memory host is carved from the same pool) plus its
//! anonymous resident pages, keyed by the process identity. The lifecycle
//! authority matches that identity against the runtime it recorded; this
//! module grants nothing.
//!
//! Sampling runs `nvidia-smi` off the caller's thread, at most every
//! [`REFRESH`], bounded by [`BOUND`]. A host without it reports no processes,
//! which credits nothing (the behaviour before this existed).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use keystone_domain::resources::{
    DeviceBytes, OutsideProcess, OutsideProcessRemainder, OutsideProcesses, ProcessResident,
};

/// How often a new sample is started when one is asked for.
pub const REFRESH: Duration = Duration::from_secs(2);
/// A sample older than this is not reported.
pub const MAX_AGE: Duration = Duration::from_secs(5);
/// The bound on one `nvidia-smi` run.
pub const BOUND: Duration = Duration::from_secs(3);
/// At most this many processes are reported per sample.
pub const MAX_PROCESSES: usize = 256;

/// ADR 0035 §8: one reading of GPU memory per (process, GPU): `(pid, device,
/// bytes)`, the device by its host-local id (`gpuN`).
pub type GpuReading = (u32, String, i64);

/// Reads GPU memory per (process, GPU).
pub type GpuCollector = dyn Fn() -> Option<Vec<GpuReading>> + Send + Sync;

/// Rows plus explicit qualification: true only for complete, non-overlapping
/// attribution across all process classes on the sampled physical devices.
pub type QualifiedGpuCollector = dyn Fn() -> Option<(Vec<GpuReading>, bool)> + Send + Sync;

enum Collector {
    Rows(Arc<GpuCollector>),
    Qualified(Arc<QualifiedGpuCollector>),
}

/// ADR 0035 §8 amendment: the largest outside holders shown on each device.
pub const MAX_OUTSIDE_PROCESSES: usize = 16;
const ANCESTOR_LEVELS: usize = 8;
const PROC_BOUND: Duration = Duration::from_millis(500);
type Sample = (Vec<ProcessResident>, BTreeMap<String, OutsideProcesses>);
type OwnedCollector =
    dyn Fn() -> Option<Vec<keystone_domain::completion::ProcessIdentity>> + Send + Sync;

#[derive(Default)]
struct State {
    last: Option<(Instant, Sample)>,
    running: bool,
}

/// Background sampler of per-process resident memory.
pub struct ResidencySampler {
    state: Mutex<State>,
    collect: Collector,
    owned: Mutex<Option<Arc<OwnedCollector>>>,
}

impl ResidencySampler {
    /// The production sampler: `nvidia-smi --query-compute-apps`, each row's
    /// GPU UUID mapped to its host device id through the host's GPU
    /// inventory (ADR 0035 §8). The inventory is read again once when a row
    /// names a UUID it does not hold; a UUID still unknown refuses the
    /// sample.
    pub fn nvidia() -> Arc<Self> {
        let inventory: Mutex<BTreeMap<String, String>> = Mutex::default();
        Self::with_source(Collector::Qualified(Arc::new(move || {
            let text = run_nvidia_smi()?;
            let mut known = inventory.lock().ok()?;
            if let Some((rows, _)) = parse_compute_apps_qualified(&text, &known) {
                // Compute-apps omits graphics processes. It remains useful
                // resident evidence, but cannot certify all outside holders.
                return Some((rows, false));
            }
            *known = inventory_devices(&crate::gpu_memory::sample()?);
            parse_compute_apps_qualified(&text, &known).map(|(rows, _)| (rows, false))
        })))
    }

    /// GPU process readings without a completeness guarantee. These retain
    /// diagnostic/resident behavior but cannot establish outside-use zero.
    pub fn with_collector(collect: Arc<GpuCollector>) -> Arc<Self> {
        Self::with_source(Collector::Rows(collect))
    }

    /// ADR 0046: an explicitly qualified source, including non-compute holders.
    /// Set completeness false whenever any rows or device attribution are unknown.
    pub fn with_qualified_collector(collect: Arc<QualifiedGpuCollector>) -> Arc<Self> {
        Self::with_source(Collector::Qualified(collect))
    }

    fn with_source(collect: Collector) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            collect,
            owned: Mutex::default(),
        })
    }

    /// Exclude recorded live engines as well as this role's descendants.
    /// A failed ownership read omits the diagnostic rather than mislabelling.
    pub fn set_owned_processes(&self, collect: Arc<OwnedCollector>) {
        if let Ok(mut owned) = self.owned.lock() {
            *owned = Some(collect);
        }
    }

    /// The latest sample no older than [`MAX_AGE`], keeping only processes
    /// that are still the same processes (pid and start ticks). Never blocks:
    /// when the sample is older than [`REFRESH`] a new one is started in the
    /// background and a later call reports it.
    pub fn current(self: &Arc<Self>) -> Vec<ProcessResident> {
        self.current_with_outside().0
    }

    /// One cached compute-apps sample, including informational outside holders.
    pub fn current_with_outside(self: &Arc<Self>) -> Sample {
        let Ok(mut state) = self.state.lock() else {
            return Sample::default();
        };
        let stale = state
            .last
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= REFRESH);
        if stale && !state.running {
            state.running = true;
            let this = self.clone();
            let spawned = std::thread::Builder::new()
                .name("keystone-residency".into())
                .spawn(move || {
                    let sample = this.sample_with_outside();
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
            Some((at, (residents, outside))) if at.elapsed() < MAX_AGE => (
                residents
                    .iter()
                    .filter(|p| start_ticks(p.pid) == Some(p.start_ticks))
                    .cloned()
                    .collect(),
                outside.clone(),
            ),
            _ => Sample::default(),
        }
    }

    /// Take one sample now, on this thread, and keep it as the latest for
    /// [`Self::current`]. For a caller that asks rarely (an admission attempt
    /// every few tens of seconds), for which a cached sample is always past
    /// [`MAX_AGE`] (found live on a 16 GB discrete GPU).
    pub fn sample_fresh(&self) -> Vec<ProcessResident> {
        self.sample_fresh_with_outside().0
    }

    /// A single fresh reading shared by admission evidence and outside holders.
    pub fn sample_fresh_with_outside(&self) -> Sample {
        let sample = self.sample_with_outside();
        if let Ok(mut state) = self.state.lock() {
            state.last = Some((Instant::now(), sample.clone()));
        }
        sample
    }

    /// ADR 0046: use the device inventory already read by this ordinary
    /// observation to associate positively empty, qualified process readings.
    /// No inventory read or additional collector call is introduced.
    pub fn sample_fresh_with_outside_for_devices(
        &self,
        devices: impl IntoIterator<Item = u32>,
    ) -> Sample {
        let sample = self.sample_with_outside_for_devices(devices);
        if let Ok(mut state) = self.state.lock() {
            state.last = Some((Instant::now(), sample.clone()));
        }
        sample
    }

    /// Take one sample now, on this thread. ADR 0035 §8: one entry per
    /// process, with its GPU memory per GPU (`per_device`) and their sum
    /// (`device_bytes`); its host pages are read once, never per GPU.
    pub fn sample_now(&self) -> Vec<ProcessResident> {
        self.sample_with_outside().0
    }

    fn sample_with_outside(&self) -> Sample {
        self.sample_with_outside_for_devices(std::iter::empty())
    }

    fn sample_with_outside_for_devices(&self, devices: impl IntoIterator<Item = u32>) -> Sample {
        let collected = match &self.collect {
            Collector::Rows(collect) => collect().map(|rows| (rows, false)),
            Collector::Qualified(collect) => collect(),
        };
        let Some((gpu, mut complete)) = collected else {
            return Sample::default();
        };
        let collect = self.owned.lock().ok().and_then(|owned| owned.clone());
        let (mut outside, ownership_complete) = match collect {
            Some(collect) => match collect() {
                Some(owned) => {
                    let boot = boot_id();
                    let mut identities_known = true;
                    let rows = gpu.iter().filter(|(pid, _, _)| {
                        let mut identities = owned.iter().filter(|identity| identity.pid == *pid);
                        let Some(identity) = identities.next() else {
                            return true;
                        };
                        let (Some(boot), Some(ticks)) = (boot.as_deref(), start_ticks(*pid)) else {
                            identities_known = false;
                            return true;
                        };
                        !std::iter::once(identity).chain(identities).any(|identity| {
                            identity.boot_id == boot && identity.start_ticks == ticks
                        })
                    });
                    let (outside, ancestry_known) =
                        outside_processes(rows, Path::new("/proc"), std::process::id());
                    (outside, identities_known && ancestry_known)
                }
                None => (BTreeMap::new(), false),
            },
            None => {
                let (outside, _) = outside_processes(&gpu, Path::new("/proc"), std::process::id());
                (outside, false)
            }
        };
        complete &= ownership_complete;
        if complete {
            for device in devices {
                outside
                    .entry(format!("gpu{device}"))
                    .or_insert_with(|| OutsideProcesses {
                        complete: true,
                        processes: Vec::new(),
                        remainder: None,
                    });
            }
        }
        for attribution in outside.values_mut() {
            attribution.complete = complete;
        }
        (resident_processes(gpu), outside)
    }
}

fn resident_processes(gpu: Vec<GpuReading>) -> Vec<ProcessResident> {
    let Some(boot_id) = boot_id() else {
        return Vec::new();
    };
    let mut processes: Vec<(u32, Vec<DeviceBytes>)> = Vec::new();
    for (pid, device, bytes) in gpu {
        let Ok(bytes) = u64::try_from(bytes) else {
            return Vec::new();
        };
        let at = match processes.iter().position(|(p, _)| *p == pid) {
            Some(at) => at,
            None => {
                processes.push((pid, Vec::new()));
                processes.len() - 1
            }
        };
        let per_device = &mut processes[at].1;
        match per_device.iter_mut().find(|d| d.device == device) {
            Some(entry) => entry.bytes = entry.bytes.saturating_add(bytes),
            None => per_device.push(DeviceBytes { device, bytes }),
        }
    }
    processes
        .into_iter()
        .take(MAX_PROCESSES)
        .filter_map(|(pid, per_device)| {
            let start_ticks = start_ticks(pid)?;
            let anonymous = anonymous_resident_bytes(pid)?;
            let gpu_bytes = per_device.iter().try_fold(0_i64, |sum, d| {
                sum.checked_add(i64::try_from(d.bytes).ok()?)
            })?;
            // ADR 0019: the two figures stay separate so a discrete host
            // credits each to its own domain; a unified host credits the
            // sum (ADR 0007).
            Some(ProcessResident {
                pid,
                boot_id: boot_id.clone(),
                start_ticks,
                bytes: gpu_bytes.checked_add(anonymous)?,
                device_bytes: gpu_bytes,
                host_bytes: anonymous,
                per_device,
            })
        })
        .collect()
}

/// ADR 0035 §8: the host device id (`gpuN`, N the driver's index) of each GPU
/// UUID in an inventory sample.
pub fn inventory_devices(sample: &crate::gpu_memory::GpuSample) -> BTreeMap<String, String> {
    sample
        .devices
        .iter()
        .map(|device| (device.uuid.clone(), format!("gpu{}", device.index)))
        .collect()
}

/// ADR 0035 §8 (owner decision 2026-11-13): identify outside GPU holders.
/// Only comm, stat and a Keystone ancestor's argv are read. No argv other than
/// the state directory leaves this function; unreadable processes retain bytes.
fn outside_processes<'a>(
    gpu: impl IntoIterator<Item = &'a GpuReading>,
    proc_root: &Path,
    own_pid: u32,
) -> (BTreeMap<String, OutsideProcesses>, bool) {
    let deadline = Instant::now() + PROC_BOUND;
    let mut identities = BTreeMap::new();
    let mut devices: BTreeMap<String, Vec<OutsideProcess>> = BTreeMap::new();
    let mut complete = true;
    for (pid, device, bytes) in gpu {
        if Instant::now() >= deadline {
            // An incomplete ownership pass must not label our own engines outside.
            return (BTreeMap::new(), false);
        }
        let Ok(bytes) = u64::try_from(*bytes) else {
            complete = false;
            continue;
        };
        if bytes == 0 {
            continue;
        }
        let identity = identities
            .entry(*pid)
            .or_insert_with(|| process_description(proc_root, *pid, own_pid));
        let Some((name, keystone, ancestry_known)) = identity else {
            continue;
        };
        complete &= *ancestry_known;
        devices
            .entry(device.clone())
            .or_default()
            .push(OutsideProcess {
                pid: *pid,
                name: name.clone(),
                bytes,
                keystone_state_dir: keystone.clone().flatten(),
                other_keystone: keystone.is_some(),
            });
    }
    let mut outside: BTreeMap<_, _> = devices
        .into_iter()
        .map(|(device, mut processes)| {
            processes.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then(a.pid.cmp(&b.pid)));
            let remainder = (processes.len() > MAX_OUTSIDE_PROCESSES).then(|| {
                let bytes = processes[MAX_OUTSIDE_PROCESSES..]
                    .iter()
                    .try_fold(0_u64, |sum, p| sum.checked_add(p.bytes));
                complete &= bytes.is_some();
                OutsideProcessRemainder {
                    count: (processes.len() - MAX_OUTSIDE_PROCESSES) as u32,
                    bytes: bytes.unwrap_or(u64::MAX),
                }
            });
            processes.truncate(MAX_OUTSIDE_PROCESSES);
            (
                device,
                OutsideProcesses {
                    complete: false,
                    processes,
                    remainder,
                },
            )
        })
        .collect();
    for attribution in outside.values_mut() {
        attribution.complete = complete;
    }
    (outside, complete)
}

/// None is ours; Some preserves an unknown name and unknown Keystone ownership.
fn process_description(
    root: &Path,
    pid: u32,
    own_pid: u32,
) -> Option<(Option<String>, Option<Option<String>>, bool)> {
    let name = proc_text(&root.join(pid.to_string()).join("comm"), 256)
        .map(|text| safe_text(text.trim(), 64).unwrap_or_else(|| "unprintable name".into()));
    let mut ancestor = pid;
    let mut keystone = None;
    for level in 0..=ANCESTOR_LEVELS {
        if ancestor == own_pid {
            return None;
        }
        if level > 0 {
            let directory = root.join(ancestor.to_string());
            if proc_text(&directory.join("comm"), 256).is_some_and(|comm| comm.trim() == "keystone")
            {
                if let Some(argv) = proc_bytes(&directory.join("cmdline"), 64 * 1024) {
                    if let Some(state_dir) = keystone_state_dir(&argv) {
                        keystone = Some(state_dir);
                    }
                }
            }
        }
        let Some(parent) = proc_text(&root.join(ancestor.to_string()).join("stat"), 4096)
            .and_then(|stat| parent_pid(&stat))
        else {
            return Some((name, keystone, false));
        };
        if parent == 0 {
            return Some((name, keystone, true));
        }
        if parent == ancestor {
            break;
        }
        ancestor = parent;
    }
    Some((name, keystone, false))
}

fn proc_bytes(path: &Path, bound: usize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(bound as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= bound).then_some(bytes)
}

fn proc_text(path: &Path, bound: usize) -> Option<String> {
    String::from_utf8(proc_bytes(path, bound)?).ok()
}

fn safe_text(text: &str, bound: usize) -> Option<String> {
    keystone_config::custom::validate_build_fingerprint(text, bound, false)
        .is_ok()
        .then(|| text.to_owned())
}

fn parent_pid(stat: &str) -> Option<u32> {
    stat.get(stat.rfind(')')? + 2..)?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// A recognized role ancestor, with only --state-dir retained. An absent,
/// inaccessible or oversized directory is explicitly unknown.
fn keystone_state_dir(argv: &[u8]) -> Option<Option<String>> {
    let mut args = argv.split(|byte| *byte == 0);
    let program = std::str::from_utf8(args.next()?).ok()?;
    if Path::new(program).file_name()? != "keystone" {
        return None;
    }
    let mut start = false;
    let mut role = false;
    let mut state_dir = None;
    while let Some(arg) = args.next() {
        if arg == b"--state-dir" {
            state_dir = args
                .next()
                .and_then(|value| std::str::from_utf8(value).ok())
                .and_then(|value| safe_text(value, 512));
            start = false;
            continue;
        }
        if let Some(value) = arg.strip_prefix(b"--state-dir=") {
            state_dir = std::str::from_utf8(value)
                .ok()
                .and_then(|value| safe_text(value, 512));
        }
        role |= start && matches!(arg, b"host" | b"standalone" | b"server");
        start = arg == b"start";
    }
    role.then_some(state_dir)
}

/// Parse `nvidia-smi --query-compute-apps=pid,gpu_uuid,used_memory
/// --format=csv,noheader,nounits` output (MiB). ADR 0035 §8: the driver
/// returns one row per process and GPU; each GPU UUID is mapped to its host
/// device id through `inventory` (UUID to `gpuN`), and repeated rows of one
/// process on one GPU are one reading. Rows whose memory the driver does not
/// report (`[N/A]`, `[Not Supported]`) are skipped; a UUID the inventory does
/// not hold, or anything else malformed, refuses the whole sample (`None`).
pub fn parse_compute_apps(
    text: &str,
    inventory: &BTreeMap<String, String>,
) -> Option<Vec<GpuReading>> {
    parse_compute_apps_qualified(text, inventory).map(|(rows, _)| rows)
}

fn parse_compute_apps_qualified(
    text: &str,
    inventory: &BTreeMap<String, String>,
) -> Option<(Vec<GpuReading>, bool)> {
    if text.len() > 64 * 1024 {
        return None;
    }
    let mut out: Vec<GpuReading> = Vec::new();
    let mut complete = true;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let mut fields = line.split(',').map(str::trim);
        let (Some(pid), Some(uuid), Some(used), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return None;
        };
        let pid: u32 = pid.parse().ok()?;
        if pid == 0 {
            return None;
        }
        let device = inventory.get(uuid)?;
        if used.starts_with('[') {
            complete = false;
            continue;
        }
        let mib: i64 = used.parse().ok()?;
        if mib < 0 {
            return None;
        }
        let bytes = mib.checked_mul(1 << 20)?;
        match out.iter_mut().find(|(p, d, _)| *p == pid && d == device) {
            Some(reading) => reading.2 = reading.2.checked_add(bytes)?,
            None => out.push((pid, device.clone(), bytes)),
        }
        if out.len() > MAX_PROCESSES * 8 {
            return None;
        }
    }
    Some((out, complete))
}

fn run_nvidia_smi() -> Option<String> {
    // A test process whose GPUs are pinned (`TEST_PINNED_GPU_ENV`, debug
    // builds only) observes no process on this machine's GPUs, as on a
    // machine without `nvidia-smi`.
    if crate::gpu_memory::gpu_pinned() {
        return None;
    }
    // SPEC §7.2: the same lookup as the memory sample: fixed paths, then PATH.
    let program = crate::gpu_memory::nvidia_smi()?;
    let mut child = Command::new(program)
        .args([
            "--query-compute-apps=pid,gpu_uuid,used_memory",
            "--format=csv,noheader,nounits",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + BOUND;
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
    if let Some(stdout) = child.stdout.take() {
        stdout.take(64 * 1024 + 1).read_to_string(&mut text).ok()?;
    }
    status.success().then_some(text)
}

/// ADR 0033 §6, A1 (lifecycle design §7): the resident set (`VmRSS`:
/// anonymous, shared and file-backed pages) of a launch's LMCache server
/// group: each of its recorded processes still alive (same boot, same start
/// ticks), summed. The basis A1's overhead allowance was measured on (found
/// live 2026-10-22, GB10: a SGLang server's 4903 MiB `VmRSS` held 329 MiB of
/// `RssFile` that `RssAnon` plus `RssShmem` missed). `None` when the
/// server's `lmcache` leader is not alive or a live member cannot be read:
/// unknown, never zero.
pub fn group_resident_bytes(group: &[keystone_domain::completion::ProcessIdentity]) -> Option<u64> {
    let boot = boot_id()?;
    let alive = |identity: &keystone_domain::completion::ProcessIdentity| {
        identity.boot_id == boot && start_ticks(identity.pid) == Some(identity.start_ticks)
    };
    if !group.iter().any(|identity| {
        identity.role == keystone_domain::completion::LMCACHE_ROLE && alive(identity)
    }) {
        return None;
    }
    group
        .iter()
        .filter(|identity| alive(identity))
        .try_fold(0_u64, |sum, identity| {
            let status = std::fs::read_to_string(format!("/proc/{}/status", identity.pid)).ok()?;
            sum.checked_add(u64::try_from(parse_vm_resident_bytes(&status)?).ok()?)
        })
}

/// ADR 0033 §6: the GPU memory `sample` attributes to the processes of
/// `group` (matched by pid, boot and start ticks), summed. `None` when the
/// sample names none of them: unknown, never zero.
pub fn group_device_bytes(
    sample: &[ProcessResident],
    group: &[keystone_domain::completion::ProcessIdentity],
) -> Option<u64> {
    let matched: Vec<i64> = sample
        .iter()
        .filter(|resident| {
            group.iter().any(|identity| {
                identity.pid == resident.pid
                    && identity.boot_id == resident.boot_id
                    && identity.start_ticks == resident.start_ticks
            })
        })
        .map(|resident| resident.device_bytes)
        .collect();
    if matched.is_empty() {
        return None;
    }
    matched.into_iter().try_fold(0_u64, |sum, bytes| {
        sum.checked_add(u64::try_from(bytes).ok()?)
    })
}

fn boot_id() -> Option<String> {
    let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let boot = raw.trim();
    (boot.len() == 36).then(|| boot.to_owned())
}

/// Field 22 of /proc/<pid>/stat, counted after the comm field's final ')'.
fn start_ticks(pid: u32) -> Option<u64> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = raw.rfind(')')?;
    raw.get(close + 2..)?
        .split_whitespace()
        .nth(19)
        .and_then(|field| field.parse().ok())
}

/// `RssAnon` plus `RssShmem` of /proc/<pid>/status, in bytes: resident pages
/// no page-cache reclaim can return to the host's availability. Pinned host
/// memory (a `host_backed` weights copy) is shared memory, not anonymous:
/// found live on a 16 GB discrete GPU, vLLM's parked copy of Qwen3-4B was
/// 11.2 GB of `RssShmem` beside 1.9 GB of `RssAnon`, and stayed after the wake.
fn anonymous_resident_bytes(pid: u32) -> Option<i64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    parse_resident_host_bytes(&status)
}

/// The `RssAnon` and `RssShmem` lines of a /proc/<pid>/status text, summed.
fn parse_resident_host_bytes(status: &str) -> Option<i64> {
    status_kib(status, "RssAnon:")?
        .checked_add(status_kib(status, "RssShmem:")?)?
        .checked_mul(1024)
}

/// The `VmRSS` line of a /proc/<pid>/status text, in bytes.
fn parse_vm_resident_bytes(status: &str) -> Option<i64> {
    status_kib(status, "VmRSS:")?.checked_mul(1024)
}

/// The kB figure of the `name` line of a /proc/<pid>/status text.
fn status_kib(status: &str, name: &str) -> Option<i64> {
    let line = status.lines().find(|line| line.starts_with(name))?;
    let mut words = line[name.len()..].split_whitespace();
    let kib: i64 = words.next()?.parse().ok()?;
    (words.next() == Some("kB") && kib >= 0).then_some(kib)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn proc_fixture() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn fixture_process(root: &Path, pid: u32, parent: u32, name: &str, argv: Option<&[u8]>) {
        let directory = root.join(pid.to_string());
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("comm"), format!("{name}\n")).unwrap();
        std::fs::write(
            directory.join("stat"),
            format!("{pid} ({name}) S {parent} 0 0"),
        )
        .unwrap();
        if let Some(argv) = argv {
            std::fs::write(directory.join("cmdline"), argv).unwrap();
        }
    }

    // T26 T29 T34: process text is optional diagnostics, not authority.
    // An unprivileged GPU holder cannot poison an inventory with its name.
    #[test]
    fn unsafe_process_names_keep_pid_and_memory_with_a_fixed_placeholder() {
        for name in ["bad\u{202e}name", "bad\nname", &"x".repeat(100)] {
            let root = proc_fixture();
            fixture_process(root.path(), 10, 1, name, None);
            let (sample, _) = outside_processes(&[(10, "gpu0".into(), 4096)], root.path(), 999);
            let process = &sample["gpu0"].processes[0];
            assert_eq!(process.name.as_deref(), Some("unprintable name"));
            assert_eq!((process.pid, process.bytes), (10, 4096));
            assert!(keystone_config::custom::validate_build_fingerprint(
                process.name.as_deref().unwrap(),
                64,
                false
            )
            .is_ok());
        }
    }

    // T26 T34: an unsafe state-directory label is omitted, not the holder.
    #[test]
    fn unsafe_other_role_paths_do_not_discard_memory_evidence() {
        for path in ["/tmp/bad\u{202e}path", "/tmp/bad\npath", &"x".repeat(513)] {
            let root = proc_fixture();
            fixture_process(root.path(), 10, 11, "worker", None);
            let argv = format!("keystone\0--state-dir\0{path}\0start\0host\0");
            fixture_process(root.path(), 11, 1, "keystone", Some(argv.as_bytes()));
            let (sample, _) = outside_processes(&[(10, "gpu0".into(), 4096)], root.path(), 999);
            let process = &sample["gpu0"].processes[0];
            assert_eq!((process.pid, process.bytes), (10, 4096));
            assert!(process.other_keystone);
            assert_eq!(process.keystone_state_dir, None);
        }
    }

    // T26 T29: a scheduler two parents below a different Keystone reports
    // only its comm and that role's state directory, never its other args.
    #[test]
    fn outside_holder_finds_a_keystone_two_parents_up() {
        let root = proc_fixture();
        fixture_process(root.path(), 10, 11, "sglang::scheduler", None);
        fixture_process(root.path(), 11, 12, "python", None);
        fixture_process(root.path(), 12, 1, "keystone", Some(
            b"/usr/local/bin/keystone\0--state-dir\0/home/owner/other-keystone\0--api-key\0SECRET\0start\0standalone\0",
        ));
        let sample = outside_processes(&[(10, "gpu0".into(), 12800 << 20)], root.path(), 999).0;
        let process = &sample["gpu0"].processes[0];
        assert_eq!(process.name.as_deref(), Some("sglang::scheduler"));
        assert_eq!(
            process.keystone_state_dir.as_deref(),
            Some("/home/owner/other-keystone")
        );
        assert!(process.other_keystone);
        assert!(!serde_json::to_string(process).unwrap().contains("SECRET"));
        assert!(
            outside_processes(&[(10, "gpu0".into(), 1)], root.path(), 12)
                .0
                .is_empty()
        );
    }

    // T26: hidden /proc keeps the driver's PID and bytes. No NVIDIA tool or
    // no compute-app rows produces no optional outside-process observation.
    #[test]
    fn hidden_process_and_absent_nvidia_are_not_errors() {
        let root = proc_fixture();
        let sample = outside_processes(&[(50, "gpu0".into(), 1024)], root.path(), 999).0;
        let process = &sample["gpu0"].processes[0];
        assert_eq!((process.pid, process.bytes), (50, 1024));
        assert_eq!(process.name, None);
        assert_eq!(process.keystone_state_dir, None);
        assert!(!process.other_keystone);
        let no_tool = ResidencySampler::with_collector(Arc::new(|| None));
        assert!(no_tool.sample_fresh_with_outside().1.is_empty());
        let no_rows = ResidencySampler::with_collector(Arc::new(|| Some(Vec::new())));
        assert!(no_rows.sample_fresh_with_outside().1.is_empty());
    }

    // T26: rows are largest first and remaining count and bytes are retained.
    #[test]
    fn outside_rows_are_capped_and_remainder_is_summed() {
        let root = proc_fixture();
        let rows: Vec<_> = (1..=20)
            .map(|pid| (pid, "gpu0".into(), i64::from(pid)))
            .collect();
        for (pid, _, _) in &rows {
            fixture_process(root.path(), *pid, 0, "outside", None);
        }
        let sample = outside_processes(&rows, root.path(), 999).0;
        let device = &sample["gpu0"];
        assert!(device.complete);
        assert_eq!(device.processes.len(), 16);
        assert_eq!(device.processes[0].pid, 20);
        assert_eq!(
            device.remainder,
            Some(OutsideProcessRemainder {
                count: 4,
                bytes: 10
            })
        );
        assert_eq!(keystone_state_dir(b"keystone\0start\0host\0"), Some(None));
        assert_eq!(
            keystone_state_dir(b"keystone\0--state-dir=/safe\0start\0host\0"),
            Some(Some("/safe".into()))
        );
        assert_eq!(keystone_state_dir(b"python\0start\0host\0"), None);
        assert_eq!(parent_pid("10 (a ) tricky) S 12 0"), Some(12));
    }

    // T26: opt-in, read-only laptop evidence. This never starts an engine.
    #[test]
    #[ignore = "reads the real NVIDIA driver and /proc; run explicitly on a GPU host"]
    fn live_outside_gpu_processes() {
        let (_, outside) = ResidencySampler::nvidia().sample_fresh_with_outside();
        println!("{}", serde_json::to_string_pretty(&outside).unwrap());
    }

    fn inventory() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("GPU-aaaa".to_string(), "gpu0".to_string()),
            ("GPU-bbbb".to_string(), "gpu1".to_string()),
        ])
    }

    // T26 T46 (ADR 0035 §8): the driver's per-process rows, in MiB, each on
    // its GPU by UUID, mapped to the host device id; unreported rows are
    // skipped and anything malformed refuses the whole sample.
    #[test]
    fn compute_app_rows_parse_strictly() {
        assert_eq!(
            parse_compute_apps(
                "1234, GPU-aaaa, 4290\n 99 , GPU-aaaa, [N/A]\n5678, GPU-bbbb, 0\n",
                &inventory()
            )
            .unwrap(),
            vec![(1234, "gpu0".into(), 4290 << 20), (5678, "gpu1".into(), 0)]
        );
        assert_eq!(parse_compute_apps("", &inventory()).unwrap(), vec![]);
        for bad in [
            "x, GPU-aaaa, 1",
            "1, GPU-aaaa, x",
            "1",
            "1, 5",
            "0, GPU-aaaa, 5",
            "1, GPU-aaaa, -5",
            "1, GPU-aaaa, 5, 6",
        ] {
            assert!(parse_compute_apps(bad, &inventory()).is_none(), "{bad}");
        }
    }

    // T46 (ADR 0035 §8): one process on two GPUs is two readings, one per
    // GPU; repeated rows of one process on one GPU are one reading; a UUID the
    // host's inventory does not hold refuses the whole sample, as a
    // malformed row does.
    #[test]
    fn a_process_on_two_gpus_reads_per_gpu_and_unknown_uuids_refuse() {
        let rows = parse_compute_apps(
            "10, GPU-aaaa, 20000\n10, GPU-bbbb, 512\n11, GPU-bbbb, 100\n11, GPU-bbbb, 28\n",
            &inventory(),
        )
        .unwrap();
        assert_eq!(
            rows,
            vec![
                (10, "gpu0".into(), 20000 << 20),
                (10, "gpu1".into(), 512 << 20),
                (11, "gpu1".into(), 128 << 20),
            ]
        );
        assert!(parse_compute_apps("10, GPU-aaaa, 1\n11, GPU-cccc, 1\n", &inventory()).is_none());
        assert!(parse_compute_apps("11, GPU-cccc, [N/A]\n", &inventory()).is_none());
        // The inventory maps each UUID to `gpu<index>`.
        let sample = crate::gpu_memory::GpuSample {
            devices: vec![crate::gpu_memory::GpuDevice {
                index: 3,
                uuid: "GPU-dddd".into(),
                pci_bus_id: "00000000:01:00.0".into(),
                name: "card".into(),
                memory: None,
            }],
            sampled_at_ms: 1,
        };
        assert_eq!(
            inventory_devices(&sample),
            BTreeMap::from([("GPU-dddd".to_string(), "gpu3".to_string())])
        );
    }

    // T26: the host figure is anonymous plus shared resident memory (a
    // pinned host_backed copy is shared memory); a status without either line
    // gives none.
    #[test]
    fn host_bytes_count_anonymous_and_shared_pages() {
        let status = "Name:\tVLLM::EngineCore\nRssAnon:\t 1828364 kB\nRssFile:\t  611900 kB\nRssShmem:\t10971276 kB\n";
        assert_eq!(
            parse_resident_host_bytes(status),
            Some((1_828_364 + 10_971_276) * 1024)
        );
        assert_eq!(parse_resident_host_bytes("RssAnon:\t 1 kB\n"), None);
        assert_eq!(
            parse_resident_host_bytes("RssAnon:\t x kB\nRssShmem:\t 1 kB\n"),
            None
        );
    }

    // T45 T26 (ADR 0033 §6, A1; found live 2026-10-22, GB10): an LMCache
    // server's resident set is `VmRSS`, its file-backed pages included, the
    // basis A1's overhead allowance was measured on; a status without it
    // gives none.
    #[test]
    fn a_server_groups_resident_set_counts_file_backed_pages() {
        let status = "Name:\tpython3\nVmRSS:\t 5020672 kB\nRssAnon:\t  446464 kB\nRssFile:\t  336896 kB\nRssShmem:\t 4237312 kB\n";
        assert_eq!(parse_vm_resident_bytes(status), Some(5_020_672 * 1024));
        assert!(parse_vm_resident_bytes(status) > parse_resident_host_bytes(status));
        assert_eq!(parse_vm_resident_bytes("RssAnon:\t 1 kB\n"), None);
        // A live group reads its leader's `VmRSS`; a dead leader reads none.
        let me = std::process::id();
        let identity = keystone_domain::completion::ProcessIdentity {
            pid: me,
            boot_id: boot_id().unwrap(),
            start_ticks: start_ticks(me).unwrap(),
            role: keystone_domain::completion::LMCACHE_ROLE.into(),
        };
        let own = std::fs::read_to_string("/proc/self/status").unwrap();
        let read = group_resident_bytes(std::slice::from_ref(&identity)).unwrap();
        let vm = parse_vm_resident_bytes(&own).unwrap() as u64;
        assert!(read.abs_diff(vm) < 64 << 20, "{read} vs {vm}");
        assert!(read as i64 > parse_resident_host_bytes(&own).unwrap());
        let gone = keystone_domain::completion::ProcessIdentity {
            start_ticks: identity.start_ticks + 1,
            ..identity
        };
        assert_eq!(group_resident_bytes(&[gone]), None);
    }

    // T26: a sample is bound to the process identity: this process's own pid
    // reports its start ticks and anonymous pages beside the GPU bytes read,
    // and a pid that does not exist is dropped.
    #[test]
    fn a_sample_binds_each_process_to_its_identity() {
        let me = std::process::id();
        let sampler = ResidencySampler::with_collector(Arc::new(move || {
            Some(vec![
                (me, "gpu0".into(), 1 << 20),
                (u32::MAX - 1, "gpu0".into(), 1 << 20),
            ])
        }));
        let sample = sampler.sample_now();
        assert_eq!(sample.len(), 1);
        assert_eq!(sample[0].pid, me);
        assert_eq!(Some(sample[0].start_ticks), start_ticks(me));
        assert!(sample[0].bytes > 1 << 20, "GPU bytes plus anonymous pages");
        // ADR 0019: the GPU bytes and the anonymous pages are also reported
        // apart, for a discrete host's device and system domains.
        assert_eq!(sample[0].device_bytes, 1 << 20);
        assert!(sample[0].host_bytes > 0);
        assert_eq!(
            sample[0].bytes,
            sample[0].device_bytes + sample[0].host_bytes
        );
    }

    // T46 (ADR 0035 §8): a process holding memory on two GPUs is one entry
    // with a reading per GPU and their sum as its device bytes; its host
    // pages are read once.
    #[test]
    fn a_process_on_two_gpus_is_one_entry_with_per_gpu_readings() {
        let me = std::process::id();
        let sampler = ResidencySampler::with_collector(Arc::new(move || {
            Some(vec![
                (me, "gpu0".into(), 3 << 20),
                (me, "gpu1".into(), 1 << 20),
            ])
        }));
        let sample = sampler.sample_now();
        assert_eq!(sample.len(), 1);
        assert_eq!(
            sample[0].per_device,
            vec![
                DeviceBytes {
                    device: "gpu0".into(),
                    bytes: 3 << 20
                },
                DeviceBytes {
                    device: "gpu1".into(),
                    bytes: 1 << 20
                },
            ]
        );
        assert_eq!(sample[0].device_bytes, 4 << 20);
        assert_eq!(
            sample[0].bytes,
            sample[0].device_bytes + sample[0].host_bytes
        );
        assert_eq!(sample[0].bytes_on("gpu1"), Some(1 << 20));
        assert_eq!(sample[0].bytes_on("gpu2"), Some(0));
    }

    // T26: `current` never blocks; the first call starts a sample and a later
    // one reports it.
    #[test]
    fn current_reports_a_background_sample() {
        let me = std::process::id();
        let sampler =
            ResidencySampler::with_collector(Arc::new(move || Some(vec![(me, "gpu0".into(), 0)])));
        let first = sampler.current();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = first;
        while seen.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            seen = sampler.current();
        }
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].pid, me);
        // A collector that fails reports nothing.
        let failing = ResidencySampler::with_collector(Arc::new(|| None));
        assert!(failing.sample_now().is_empty());
    }
}

// T59 / ADR 0046: unavailable driver values cannot certify complete attribution.
#[cfg(test)]
mod outside_qualification_tests {
    use super::*;

    #[test]
    fn unreported_memory_is_incomplete_but_keeps_resident_rows() {
        let inventory = BTreeMap::from([("GPU-a".into(), "gpu0".into())]);
        let (rows, complete) =
            parse_compute_apps_qualified("1, GPU-a, 2\n2, GPU-a, [N/A]", &inventory).unwrap();
        assert_eq!(rows, vec![(1, "gpu0".into(), 2 << 20)]);
        assert!(!complete);
        assert!(parse_compute_apps_qualified("bad", &inventory).is_none());
    }

    #[test]
    fn qualified_empty_sample_needs_successful_collection_and_ownership() {
        let devices = [0, 1];
        let sampler =
            ResidencySampler::with_qualified_collector(Arc::new(|| Some((Vec::new(), true))));
        assert!(sampler
            .sample_fresh_with_outside_for_devices(devices)
            .1
            .is_empty());
        sampler.set_owned_processes(Arc::new(|| Some(Vec::new())));
        let outside = sampler.sample_fresh_with_outside_for_devices(devices).1;
        assert_eq!(outside.len(), 2);
        for attribution in outside.values() {
            assert!(attribution.complete);
            assert!(attribution.processes.is_empty());
            assert!(attribution.remainder.is_none());
        }
        sampler.set_owned_processes(Arc::new(|| None));
        assert!(sampler
            .sample_fresh_with_outside_for_devices(devices)
            .1
            .is_empty());
        let failed = ResidencySampler::with_qualified_collector(Arc::new(|| None));
        failed.set_owned_processes(Arc::new(|| Some(Vec::new())));
        assert!(failed
            .sample_fresh_with_outside_for_devices(devices)
            .1
            .is_empty());
        let legacy = ResidencySampler::with_collector(Arc::new(|| Some(Vec::new())));
        legacy.set_owned_processes(Arc::new(|| Some(Vec::new())));
        assert!(legacy
            .sample_fresh_with_outside_for_devices(devices)
            .1
            .is_empty());
    }

    #[test]
    fn incomplete_collection_never_fills_in_zero_for_a_device() {
        let sampler =
            ResidencySampler::with_qualified_collector(Arc::new(|| Some((Vec::new(), false))));
        sampler.set_owned_processes(Arc::new(|| Some(Vec::new())));
        assert!(sampler
            .sample_fresh_with_outside_for_devices([0])
            .1
            .is_empty());
    }

    #[test]
    fn only_owned_processes_positively_attribute_zero_outside_bytes() {
        let me = std::process::id();
        let sampler = ResidencySampler::with_qualified_collector(Arc::new(move || {
            Some((vec![(me, "gpu0".into(), 1024)], true))
        }));
        sampler.set_owned_processes(Arc::new(|| Some(Vec::new())));
        let outside = sampler.sample_fresh_with_outside_for_devices([0]).1;
        assert!(outside["gpu0"].complete);
        assert!(outside["gpu0"].processes.is_empty());
        assert!(outside["gpu0"].remainder.is_none());
    }

    #[test]
    fn unreadable_ancestry_and_overflowing_remainders_are_incomplete() {
        let root = tempfile::tempdir().unwrap();
        let rows: Vec<_> = (1..=20).map(|pid| (pid, "gpu0".into(), i64::MAX)).collect();
        let (outside, complete) = outside_processes(&rows, root.path(), u32::MAX);
        assert!(!complete);
        assert!(!outside["gpu0"].complete);
        assert_eq!(outside["gpu0"].remainder.as_ref().unwrap().bytes, u64::MAX);
    }
}
