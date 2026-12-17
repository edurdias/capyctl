//! Publication of the host's NVIDIA device inventory at role boot.
//!
//! SPEC §3: the versioned inventory digest (`keystone-nvidia-inventory-v1`,
//! computed by `runtime/sglang_device.py`) is a host fact, published at boot
//! exactly like the fingerprints, and each device's physical UUID is what the
//! guarded launcher sets the engine child's `CUDA_VISIBLE_DEVICES` from. Both
//! are published only when the bounded, closed-error collector
//! observes an inventory: a machine with no NVIDIA devices publishes nothing,
//! and an SGLang deployment then fails placement honestly at the native gate
//! instead of the host claiming devices it cannot see.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use keystone_agent::gpu_memory::GpuSample;
use serde_json::Value;

/// How long the collector is given before the publication is abandoned. The
/// collector itself is import-free and reads only bounded kernel files, so a
/// collection that outlives this bound is a wedged host, and the fail-closed
/// shape — publishing nothing — is the answer, not an unbounded wait.
const BOUND: Duration = Duration::from_secs(30);

/// Bind the runtime namespace to the verified directory, including custom
/// directory names, without importing a package from the ambient search path.
const COLLECTOR: &str = "import runpy, sys, types\n\
    runtime = types.ModuleType('runtime')\n\
    runtime.__path__ = [sys.argv[1]]\n\
    sys.modules['runtime'] = runtime\n\
    runpy.run_module('runtime.sglang_device', run_name='__main__')";

/// Closed boot diagnostics; never retain subprocess output or exception values.
#[derive(Clone, Copy)]
enum CollectionFailure {
    MissingInterpreter,
    UntrustedRuntime,
    Timeout,
    HostnameRefused,
    ArchitectureRefused,
    NoDevices,
    MalformedOutput,
    CollectorError,
}

impl CollectionFailure {
    fn reason(self) -> &'static str {
        match self {
            Self::MissingInterpreter => "missing_interpreter",
            Self::UntrustedRuntime => "untrusted_runtime",
            Self::Timeout => "timeout",
            Self::HostnameRefused => "hostname_refused",
            Self::ArchitectureRefused => "architecture_refused",
            Self::NoDevices => "no_devices",
            Self::MalformedOutput => "malformed_output",
            Self::CollectorError => "collector_error",
        }
    }

    fn from_io(error: std::io::Error) -> Self {
        match error.kind() {
            std::io::ErrorKind::NotFound => Self::MissingInterpreter,
            std::io::ErrorKind::TimedOut => Self::Timeout,
            _ => Self::CollectorError,
        }
    }
}

/// What a boot publishes about the host's NVIDIA devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryPublication {
    /// Host identity observed in the same inventory as its digest.
    pub host_id: String,
    /// The collector's `keystone-nvidia-inventory-v1` digest, as the host policy's
    /// `device_inventory_digest` carries it.
    pub digest: String,
    /// Each device's physical UUID, keyed by the driver index `nvidia-smi`
    /// reports for it — the `N` of the host policy's device `gpuN` (design §7:
    /// every observed GPU is published with its own UUID).
    ///
    /// Design §1: a UUID is published only when the inventory collector and
    /// `nvidia-smi` observe the same UUID at the same PCI address for every
    /// device; any disagreement publishes no UUIDs (fail closed) while the
    /// digest, which is the inventory's own fact, is still published. Without
    /// an `nvidia-smi` sample only a single-device inventory names its device
    /// (as `gpu0`, the one entry such a host publishes); more than one device
    /// cannot be keyed by index, so none is.
    pub physical_gpu_uuids: BTreeMap<u32, String>,
    /// ADR 0033 §7 (amendment A12): each device's product name as the boot
    /// `nvidia-smi` sample reports it, keyed by the same driver index; empty
    /// without a sample. The qualified LMCache parking table is keyed on it.
    pub product_names: BTreeMap<u32, String>,
}

/// Run the collector from the verified `runtime_dir` with isolated Python
/// imports. Every failure publishes nothing and emits one role warning with a
/// closed reason class, never raw paths, host identities or exception values.
///
/// `sample` is the boot's one `nvidia-smi` sample, which the device UUIDs are
/// corroborated against and keyed by (see
/// [`InventoryPublication::physical_gpu_uuids`]).
///
/// A test process whose GPUs are pinned
/// ([`keystone_agent::gpu_memory::TEST_PINNED_GPU_ENV`], debug builds only)
/// collects nothing: the machine running it is not the one the pin states.
pub fn collect(runtime_dir: &Path, sample: Option<&GpuSample>) -> Option<InventoryPublication> {
    if keystone_agent::gpu_memory::gpu_pinned() {
        return None;
    }
    finish_collection(run_collector(runtime_dir), sample)
}

/// The seam a test stubs instead of running Python.
pub fn collect_with(
    runtime_dir: &Path,
    sample: Option<&GpuSample>,
    run: &dyn Fn(&Path) -> std::io::Result<String>,
) -> Option<InventoryPublication> {
    finish_collection(run(runtime_dir).map_err(CollectionFailure::from_io), sample)
}

fn finish_collection(
    collected: Result<String, CollectionFailure>,
    sample: Option<&GpuSample>,
) -> Option<InventoryPublication> {
    let result = collected
        .and_then(|raw| publication(&raw, sample).ok_or(CollectionFailure::MalformedOutput));
    match result {
        Ok(publication) => Some(publication),
        // A host without NVIDIA devices is a supported shape, not a fault:
        // it gets a notice, and nothing for the operator to resolve.
        Err(CollectionFailure::NoDevices) => {
            keystone_domain::role_log::notice(
                keystone_domain::role_log::Level::Notice,
                "no NVIDIA devices were found on this host, so no device inventory is published",
            );
            None
        }
        Err(failure) => {
            crate::roles::role_warning(&format!(
                "NVIDIA device inventory was not published (reason={}); \
                 resolve the collection failure and restart the role",
                failure.reason()
            ));
            None
        }
    }
}

/// Runs the collector and returns its stdout, bounded.
fn run_collector(runtime_dir: &Path) -> Result<String, CollectionFailure> {
    // SPEC §13.3 / T21 T37: check the tree and its ancestors before any Python
    // executes, using the same trust rules as native launch admission.
    keystone_adapters::sglang::SglangLaunch::validate_wrapper_path(
        &runtime_dir.join("sglang_device.py"),
    )
    .map_err(|_| CollectionFailure::UntrustedRuntime)?;
    keystone_agent::runtime_integrity::verify(runtime_dir, &["sglang_device.py"])
        .map_err(|_| CollectionFailure::UntrustedRuntime)?;
    // Ignore Python environment/site hooks and never create cached bytecode.
    let mut child = Command::new("python3")
        .arg("-I")
        .arg("-S")
        .arg("-B")
        .arg("-c")
        .arg(COLLECTOR)
        .arg(runtime_dir)
        .current_dir(runtime_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(CollectionFailure::from_io)?;
    let deadline = Instant::now() + BOUND;
    let status = loop {
        match child
            .try_wait()
            .map_err(|_| CollectionFailure::CollectorError)?
        {
            Some(status) => break status,
            None if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(CollectionFailure::Timeout);
            }
        }
    };
    if !status.success() {
        let mut reason = [0; 64];
        let read = match child.stderr.take() {
            Some(mut stderr) => std::io::Read::read(&mut stderr, &mut reason)
                .map_err(|_| CollectionFailure::CollectorError)?,
            None => 0,
        };
        return Err(match &reason[..read] {
            b"device_inventory_hostname_refused\n" => CollectionFailure::HostnameRefused,
            b"device_inventory_architecture_refused\n" => CollectionFailure::ArchitectureRefused,
            b"device_inventory_no_devices\n" => CollectionFailure::NoDevices,
            _ => CollectionFailure::CollectorError,
        });
    }
    let mut printed = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        // The child has exited, so this reads what it left in the pipe.
        std::io::Read::read_to_string(&mut stdout, &mut printed)
            .map_err(|_| CollectionFailure::MalformedOutput)?;
    }
    Ok(printed)
}

/// The closed parse of the collector's JSON document. The digest must be the
/// exact 64 lowercase hex characters the host policy validates, and every
/// device UUID the exact shape `runtime/sglang_device.py` validates; anything
/// else is a document the host does not publish from.
pub fn publication(raw: &str, sample: Option<&GpuSample>) -> Option<InventoryPublication> {
    let document: Value = serde_json::from_str(raw.trim()).ok()?;
    let host_id = document["host_id"].as_str()?;
    if host_id.is_empty()
        || host_id.len() > 253
        || !host_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return None;
    }
    let digest = document["digest"].as_str()?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let devices = document["devices"].as_array()?;
    // The collector refuses an empty inventory with a closed stderr reason,
    // so an empty list here is a malformed document, not a host fact.
    if devices.is_empty() {
        return None;
    }
    // The collector never publishes a device without its validated UUID, so a
    // document that claims otherwise is malformed and publishes nothing.
    let observed = devices
        .iter()
        .map(|device| {
            let uuid = device["physical_gpu_uuid"]
                .as_str()
                .filter(|uuid| is_physical_uuid(uuid))?;
            Some((uuid, device["pci_address"].as_str()))
        })
        .collect::<Option<Vec<_>>>()?;
    let physical_gpu_uuids = match sample {
        Some(sample) => corroborated(&observed, sample).unwrap_or_default(),
        // No index to key by: only the single device a `gpu0` host names.
        None => match observed.as_slice() {
            [(uuid, _)] => BTreeMap::from([(0, (*uuid).to_owned())]),
            _ => BTreeMap::new(),
        },
    };
    Some(InventoryPublication {
        host_id: host_id.to_owned(),
        digest: digest.to_owned(),
        physical_gpu_uuids,
        product_names: sample.map(product_names).unwrap_or_default(),
    })
}

/// Design §1: the inventory's devices keyed by `nvidia-smi`'s index, or `None`
/// unless both observe exactly the same devices — the same UUID at the same PCI
/// address, one for one.
fn corroborated(
    observed: &[(&str, Option<&str>)],
    sample: &GpuSample,
) -> Option<BTreeMap<u32, String>> {
    if observed.len() != sample.devices.len() {
        return None;
    }
    let mut keyed = BTreeMap::new();
    for (uuid, pci_address) in observed {
        let address = pci_bus_id((*pci_address)?)?;
        let device = sample
            .devices
            .iter()
            .find(|device| pci_bus_id(&device.pci_bus_id) == Some(address.clone()))?;
        if device.uuid != *uuid || keyed.insert(device.index, (*uuid).to_owned()).is_some() {
            return None;
        }
    }
    Some(keyed)
}

/// A PCI address in one comparable form. The collector writes the kernel's
/// `dddd:bb:dd.f`; `nvidia-smi` writes an eight-digit, upper-case domain
/// (`0000000F:01:00.0`). Both name the domain as hex, so it is compared as a
/// number and the rest case-insensitively.
fn pci_bus_id(address: &str) -> Option<(u32, String)> {
    let (domain, rest) = address.split_once(':')?;
    if domain.is_empty() || rest.is_empty() {
        return None;
    }
    Some((
        u32::from_str_radix(domain, 16).ok()?,
        rest.to_ascii_lowercase(),
    ))
}

/// The physical UUID shape `runtime/sglang_device.py` validates (`GPU-` +
/// 8-4-4-4 lowercase hex). Both sides refuse exactly the same inputs.
pub fn is_physical_uuid(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("GPU-") else {
        return false;
    };
    rest.len() == 36
        && rest.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}

/// SPEC §3 / T22: a remote host publishes the same freshly observed placement
/// evidence as standalone. Explicit policy pins are never replaced; the native
/// gate must still corroborate them. The enrolled name is not a kernel hostname.
pub fn publish_host(document: &mut Value, inventory: Option<&InventoryPublication>) {
    let Some(inventory) = inventory else {
        return;
    };
    if document["device_inventory_digest"].is_null() {
        document["device_inventory_digest"] = Value::String(inventory.digest.clone());
    }
    let Some(devices) = document["resource_policy"]["devices"].as_object_mut() else {
        return;
    };
    for (index, uuid) in &inventory.physical_gpu_uuids {
        if let Some(device) = devices.get_mut(&format!("gpu{index}")) {
            if device["physical_gpu_uuid"].is_null() {
                device["physical_gpu_uuid"] = Value::String(uuid.clone());
            }
        }
    }
    // ADR 0033 §7 (amendment A12): each device's product name, on its `gpuN`
    // entry by driver index like the UUID; a stated name is never replaced.
    for (index, name) in &inventory.product_names {
        if let Some(device) = devices.get_mut(&format!("gpu{index}")) {
            if device.is_object() && device["product_name"].is_null() {
                device["product_name"] = Value::String(name.clone());
            }
        }
    }
}

/// ADR 0033 §7 (amendment A12): each sampled device's product name as
/// `nvidia-smi` reports it, keyed by its driver index; a name that is not a
/// table key (`lmcache::table_key`) is left out.
fn product_names(sample: &GpuSample) -> BTreeMap<u32, String> {
    sample
        .devices
        .iter()
        .filter_map(|device| {
            keystone_config::lmcache::table_key(&device.name)
                .map(|name| (device.index, name.to_owned()))
        })
        .collect()
}
