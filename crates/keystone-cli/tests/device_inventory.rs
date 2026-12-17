//! The host's device-inventory publication path.
//!
//! SPEC §3: the NVIDIA inventory digest and the selected device's physical
//! UUID are host facts published at boot, and they are the two prerequisites
//! the SGLang placement gate needs (the host document the launch is qualified
//! against must carry them). Most tests stub the Python collector; the runtime
//! trust tests execute a small fixture instead. These test closed publication
//! and safe collection, never a real GPU.
//! Nothing here qualifies a native engine recipe (SPEC §18).

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use keystone_agent::gpu_memory::{GpuDevice, GpuMemory, GpuSample, HostShape};
use keystone_cli::device_inventory::{collect_with, is_physical_uuid};
use keystone_cli::standalone_config;
use keystone_config::engine_policy::Engine;
use keystone_controller::EngineInstallation;

const DIGEST: &str = "2124d5550ed2316a62493cd335399bea795ffa074e07207c8b1d2f3a729387dd";
const UUID: &str = "GPU-09631200-fdff-a345-295f-a1a6f84b2f84";

fn collector_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let runtime = root.path().join("runtime");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = inventory_json(serde_json::json!([{"physical_gpu_uuid": UUID}]));
    std::fs::write(
        runtime.join("sglang_device.py"),
        format!(
            "from pathlib import Path\nPath(__file__).with_name('executed').touch()\nprint({output:?})\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        runtime.join("sglang_device.py"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    (root, runtime)
}

// T21 T37: refuse unsafe collector code before it can run at role boot.
#[test]
fn unsafe_inventory_runtime_never_executes() {
    use std::os::unix::fs::symlink;
    for unsafe_part in ["module", "helper", "runtime", "ancestor", "symlink"] {
        let (root, runtime) = collector_fixture();
        let module = runtime.join("sglang_device.py");
        let helper = runtime.join("helper.py");
        let path = match unsafe_part {
            "module" => &module,
            "helper" => {
                std::fs::write(&helper, "# helper\n").unwrap();
                &helper
            }
            "runtime" => &runtime,
            "ancestor" => root.path(),
            "symlink" => {
                let original = root.path().join("collector.py");
                std::fs::rename(&module, &original).unwrap();
                symlink(original, &module).unwrap();
                &module
            }
            _ => unreachable!(),
        };
        if unsafe_part != "symlink" {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o777)).unwrap();
        }
        assert!(
            keystone_cli::device_inventory::collect(&runtime, None).is_none(),
            "accepted unsafe {unsafe_part}"
        );
        assert!(
            !runtime.join("executed").exists(),
            "ran unsafe {unsafe_part}"
        );
        assert!(!root.path().join("executed").exists(), "ran symlink target");
    }
}

// T21 T37: use exactly the verified directory with isolated Python imports.
#[test]
fn trusted_inventory_runtime_uses_isolated_imports_and_relative_helpers() {
    let (root, runtime) = collector_fixture();
    let selected = root.path().join("custom-runtime");
    std::fs::rename(&runtime, &selected).unwrap();
    std::fs::write(
        selected.join("helper.py"),
        format!(
            "output = {:?}\n",
            inventory_json(serde_json::json!([{"physical_gpu_uuid": UUID}]))
        ),
    )
    .unwrap();
    std::fs::set_permissions(
        selected.join("helper.py"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    std::fs::write(
        selected.join("sglang_device.py"),
        "import sys\nassert sys.flags.isolated and sys.flags.no_site and sys.dont_write_bytecode\nfrom .helper import output\nprint(output)\n",
    )
    .unwrap();
    let poison = "from pathlib import Path\nPath(__file__).with_name('wrong-import').touch()\nraise RuntimeError('wrong import')\n";
    std::fs::write(root.path().join("runtime.py"), poison).unwrap();
    std::fs::write(root.path().join("sitecustomize.py"), poison).unwrap();
    keystone_adapters::sglang::SglangLaunch::validate_wrapper_path(
        &selected.join("sglang_device.py"),
    )
    .expect("fixture path is trusted");
    keystone_agent::runtime_integrity::verify(&selected, &["sglang_device.py"])
        .expect("fixture runtime is trusted");
    let published = keystone_cli::device_inventory::collect(&selected, None)
        .expect("a trusted custom runtime must collect successfully");
    assert_eq!(published.digest, DIGEST);
    assert_eq!(published.physical_gpu_uuids[&0], UUID);
    assert!(!root.path().join("wrong-import").exists());
    assert!(!selected.join("__pycache__").exists());
}

fn inventory_json(devices: serde_json::Value) -> String {
    serde_json::json!({
        "schema": "keystone-nvidia-inventory-v1",
        "host_id": "host-a",
        "digest": DIGEST,
        "devices": devices,
    })
    .to_string()
}

fn named(
    installation: &EngineInstallation,
) -> Vec<keystone_controller::engine_provider::NamedInstallation> {
    vec![keystone_controller::engine_provider::NamedInstallation {
        profile: "local".into(),
        installation: installation.clone(),
    }]
}

fn installation() -> EngineInstallation {
    EngineInstallation {
        engine: Engine::Sglang,
        executable: "/opt/venv/bin/python3".into(),
        build_fingerprint: "0.5.20".into(),
        engine_config: serde_json::json!({"memory": {"kv_cache": "16GiB"}}),
        kv_cache_declared: false,
        deep_park: true,
        trust_remote_code: false,
        models_root: "/srv/models".into(),
        runtime_dir: "/opt/keystone/runtime".into(),
        args: Vec::new(),
        installation_drift: Default::default(),
        cuda_home: None,
        engine_ports: (8100, 8199),
        registered: None,
    }
}

/// The boot publishes the digest, and — because the inventory holds exactly one
/// device, the shape this host's single `gpu0` policy can honestly name — the
/// device's physical UUID on the device entry.
#[test]
fn a_boot_with_an_inventory_publishes_the_digest_and_the_single_devices_uuid() {
    let published = collect_with(Path::new("/any"), None, &|_root| {
        Ok(inventory_json(serde_json::json!([
            {"physical_gpu_uuid": UUID, "pci_address": "000f:01:00.0",
             "device_minor": 0, "vendor_id": "0x10de", "device_id": "0x2e12"}
        ])))
    })
    .expect("a well-formed inventory publishes");
    assert_eq!(published.digest, DIGEST);
    assert_eq!(published.host_id, "host-a");
    assert_eq!(
        published.physical_gpu_uuids,
        BTreeMap::from([(0, UUID.to_owned())])
    );

    let host = standalone_config::host_policy(
        &named(&installation()),
        "env-1",
        1 << 40,
        Some(&published),
        &HostShape::Unified,
        keystone_config::engine_settings::DEFAULT_ENGINE_PORTS,
    );
    assert_eq!(host["device_inventory_digest"], DIGEST);
    assert_eq!(host["name"], "host-a");
    assert_eq!(
        host["resource_policy"]["devices"]["gpu0"]["physical_gpu_uuid"],
        UUID
    );
    // The published table must actually resolve: what a deployment is qualified
    // against is the table, not the JSON fragment a test read.
    keystone_config::effective::resolve_effective(
        &standalone_config::deployment_document(
            "m",
            "m",
            &keystone_config::effective::ModelSource::Local {
                path: "/srv/models/m".into(),
            },
            &keystone_cli::standalone_config::TemplateMemory::Unified {
                capacity_bytes: 1 << 40,
            },
            standalone_config::DEFAULT_REQUEST_DEADLINE,
            true,
            "local",
        )
        .expect("the unified template"),
        &host,
    )
    .expect("the published host resolves with its placement evidence");
}

/// A host with no NVIDIA inventory — the collector printed nothing, refused,
/// overran its bound, or produced a malformed document — publishes nothing:
/// no digest, no UUID. Honest absence, not an invented placeholder.
#[test]
fn a_boot_without_an_inventory_publishes_nothing() {
    let outcomes: Vec<std::io::Result<String>> = vec![
        Err(std::io::Error::other("the collector refused")),
        Ok(String::new()),
        Ok("device_observation_denied".to_string()),
        Ok(inventory_json(serde_json::json!([]))),
        Ok(format!(
            "{{\"digest\": \"{}\", \"devices\": []}}",
            "a".repeat(64)
        )),
        Ok(format!(
            "{{\"digest\": \"{}\", \"devices\": [{{\"physical_gpu_uuid\": \"{UUID}\"}}]}}",
            "Z".repeat(64)
        )),
        Ok(inventory_json(serde_json::json!([
            {"physical_gpu_uuid": "0", "pci_address": "000f:01:00.0",
             "device_minor": 0, "vendor_id": "0x10de", "device_id": "0x2e12"}
        ]))),
    ];
    for outcome in outcomes {
        let published = collect_with(Path::new("/any"), None, &|_root| match &outcome {
            Ok(text) => Ok(text.clone()),
            Err(error) => Err(std::io::Error::new(error.kind(), error.to_string())),
        });
        assert!(
            published.is_none(),
            "a host without an observable inventory publishes nothing: {outcome:?}"
        );
    }
    // And the published table carries neither field, so the host policy is
    // byte-identical to a host that never observed a device.
    let host = standalone_config::host_policy(
        &named(&installation()),
        "env-1",
        1 << 40,
        None,
        &HostShape::NoGpu,
        keystone_config::engine_settings::DEFAULT_ENGINE_PORTS,
    );
    assert!(
        host["device_inventory_digest"].is_null(),
        "no inventory, no digest"
    );
    assert!(
        host["resource_policy"]["devices"]["gpu0"]["physical_gpu_uuid"].is_null(),
        "no inventory, no device UUID"
    );
}

// T21 T22 T37: one boot warning explains the closed collection failure, without
// exposing subprocess stderr, hostnames or arbitrary exception values.
#[test]
fn boot_inventory_warning_is_closed_and_emitted_once() {
    const CASE_ENV: &str = "KEYSTONE_TEST_INVENTORY_WARNING_CASE";
    if let Ok(case) = std::env::var(CASE_ENV) {
        match case.as_str() {
            "missing_interpreter"
            | "timeout"
            | "collector_error"
            | "malformed_output"
            | "success" => {
                let published = collect_with(Path::new("/any"), None, &|_| match case.as_str() {
                    "missing_interpreter" => Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "private interpreter path",
                    )),
                    "timeout" => Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "private timeout details",
                    )),
                    "collector_error" => Err(std::io::Error::other("private exception value")),
                    "malformed_output" => Ok("private malformed output".to_owned()),
                    "success" => Ok(inventory_json(serde_json::json!([
                        {"physical_gpu_uuid": UUID}
                    ]))),
                    _ => unreachable!(),
                });
                assert_eq!(published.is_some(), case == "success");
            }
            _ => {
                let (_root, runtime) = collector_fixture();
                if case == "untrusted_runtime" {
                    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o777))
                        .unwrap();
                } else {
                    let reason = match case.as_str() {
                        "hostname_refused" => "device_inventory_hostname_refused",
                        "architecture_refused" => "device_inventory_architecture_refused",
                        "no_devices" => "device_inventory_no_devices",
                        "unknown_stderr" => "private exception value",
                        _ => unreachable!(),
                    };
                    std::fs::write(
                        runtime.join("sglang_device.py"),
                        format!(
                            "import sys\nprint({reason:?}, file=sys.stderr)\nraise SystemExit(1)\n"
                        ),
                    )
                    .unwrap();
                }
                assert!(keystone_cli::device_inventory::collect(&runtime, None).is_none());
            }
        }
        return;
    }
    for case in [
        "missing_interpreter",
        "untrusted_runtime",
        "timeout",
        "hostname_refused",
        "architecture_refused",
        "no_devices",
        "malformed_output",
        "collector_error",
        "unknown_stderr",
        "success",
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "boot_inventory_warning_is_closed_and_emitted_once",
                "--nocapture",
            ])
            .env(CASE_ENV, case)
            .env_remove(keystone_agent::gpu_memory::TEST_PINNED_GPU_ENV)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "warning fixture failed: {output:?}"
        );
        let stderr = String::from_utf8(output.stderr).unwrap();
        let warnings: Vec<serde_json::Value> = stderr
            .lines()
            .map(|line| serde_json::from_str(line).expect("role warning is JSON"))
            .collect();
        if case == "success" {
            assert!(warnings.is_empty(), "successful collection must not warn");
        } else if case == "no_devices" {
            // A supported host shape: one notice, no failure and no demand.
            assert_eq!(
                warnings,
                vec![serde_json::json!({
                    "level": "notice",
                    "message": "no NVIDIA devices were found on this host, so no device \
                                inventory is published",
                })],
            );
            assert!(!stderr.contains("failure") && !stderr.contains("resolve"));
        } else {
            let reason = if case == "unknown_stderr" {
                "collector_error"
            } else {
                case
            };
            assert_eq!(
                warnings,
                vec![serde_json::json!({
                    "level": "warning",
                    "message": format!(
                        "NVIDIA device inventory was not published (reason={reason}); \
                         resolve the collection failure and restart the role"
                    ),
                })],
                "one closed warning for {case}"
            );
        }
        assert!(
            !stderr.contains("private"),
            "failure details must stay private"
        );
    }
}

/// Without an `nvidia-smi` sample more than one device cannot be keyed by the
/// driver index its `gpuN` entry names: the digest is published (the inventory
/// is real), no UUID is, and an SGLang deployment then fails placement closed
/// at the native gate.
#[test]
fn a_multi_device_inventory_publishes_the_digest_but_names_no_device() {
    let published = collect_with(Path::new("/any"), None, &|_root| {
        Ok(inventory_json(serde_json::json!([
            {"physical_gpu_uuid": UUID, "pci_address": "000f:01:00.0",
             "device_minor": 0, "vendor_id": "0x10de", "device_id": "0x2e12"},
            {"physical_gpu_uuid": "GPU-11111111-2222-3333-4444-555555555555",
             "pci_address": "000f:02:00.0", "device_minor": 1,
             "vendor_id": "0x10de", "device_id": "0x2e12"}
        ])))
    })
    .expect("a real inventory publishes its digest");
    assert_eq!(published.digest, DIGEST);
    assert_eq!(published.host_id, "host-a");
    assert!(published.physical_gpu_uuids.is_empty());
    let host = standalone_config::host_policy(
        &named(&installation()),
        "env-1",
        1 << 40,
        Some(&published),
        &HostShape::Unified,
        keystone_config::engine_settings::DEFAULT_ENGINE_PORTS,
    );
    assert_eq!(host["device_inventory_digest"], DIGEST);
    assert_eq!(host["name"], "host-a");
    assert!(host["resource_policy"]["devices"]["gpu0"]["physical_gpu_uuid"].is_null());
}

/// The UUID parser refuses exactly what `runtime/sglang_device.py` refuses:
/// the `GPU-` prefix and the 8-4-4-4 lowercase hex shape.
#[test]
fn the_uuid_shape_refuses_what_the_collector_refuses() {
    assert!(is_physical_uuid(UUID));
    assert!(is_physical_uuid("GPU-1a2b3c4d-5e6f-7a8b-9c0d-1e2f3a4b5c6d"));
    for bad in [
        "",
        "gpu-1a2b3c4d-5e6f-7a8b-9c0d-1e2f3a4b5c6d",
        "GPU-1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d",
        "GPU-1A2B3C4D-5E6F-7A8B-9C0D-1E2F3A4B5C6D",
        "GPU-1a2b3c4d_5e6f-7a8b-9c0d-1e2f3a4b5c6d",
        "GPU-1a2b3c4d-5e6f-7a8b-9c0d-1e2f3a4b5c6",
        "0",
    ] {
        assert!(!is_physical_uuid(bad), "{bad} is not a physical UUID");
    }
}

const OTHER_UUID: &str = "GPU-11111111-2222-3333-4444-555555555555";

fn two_devices() -> String {
    inventory_json(serde_json::json!([
        {"physical_gpu_uuid": UUID, "pci_address": "0000:01:00.0",
         "device_minor": 0, "vendor_id": "0x10de", "device_id": "0x2684"},
        {"physical_gpu_uuid": OTHER_UUID, "pci_address": "0000:02:00.0",
         "device_minor": 1, "vendor_id": "0x10de", "device_id": "0x2684"}
    ]))
}

/// `nvidia-smi`'s view of a device: its index, UUID and eight-digit,
/// upper-case PCI domain.
fn smi(index: u32, uuid: &str, bus: u32) -> GpuDevice {
    GpuDevice {
        index,
        uuid: uuid.into(),
        pci_bus_id: format!("00000000:{bus:02X}:00.0"),
        name: "RTX".into(),
        memory: Some(GpuMemory {
            total_bytes: 24 << 30,
            used_bytes: 0,
            free_bytes: 24 << 30,
        }),
    }
}

fn sample(devices: Vec<GpuDevice>) -> GpuSample {
    GpuSample {
        devices,
        sampled_at_ms: 1,
    }
}

// T26 (design §7): two GPUs publish both UUIDs, each keyed by the driver
// index its `gpuN` entry names, and the digest is the inventory's own.
#[test]
fn a_two_device_inventory_publishes_both_uuids_and_the_same_digest() {
    // The driver index need not follow PCI order: the key is `nvidia-smi`'s.
    let observed = sample(vec![smi(0, OTHER_UUID, 2), smi(1, UUID, 1)]);
    let published = collect_with(Path::new("/any"), Some(&observed), &|_root| {
        Ok(two_devices())
    })
    .expect("a corroborated inventory publishes");
    assert_eq!(published.digest, DIGEST);
    assert_eq!(
        published.physical_gpu_uuids,
        BTreeMap::from([(0, OTHER_UUID.to_owned()), (1, UUID.to_owned())])
    );
    let unsampled = collect_with(Path::new("/any"), None, &|_root| Ok(two_devices())).unwrap();
    assert_eq!(
        unsampled.digest, published.digest,
        "the digest does not change"
    );

    let host = standalone_config::host_policy(
        &named(&installation()),
        "env-1",
        1 << 40,
        Some(&published),
        &HostShape::Discrete(observed.devices.clone()),
        keystone_config::engine_settings::DEFAULT_ENGINE_PORTS,
    );
    assert_eq!(host["device_inventory_digest"], DIGEST);
    let devices = &host["resource_policy"]["devices"];
    assert_eq!(devices["gpu0"]["physical_gpu_uuid"], OTHER_UUID);
    assert_eq!(devices["gpu1"]["physical_gpu_uuid"], UUID);
    // ADR 0033 amendment A12 (T45): each device's product name, by index.
    assert_eq!(
        (
            &devices["gpu0"]["product_name"],
            &devices["gpu1"]["product_name"]
        ),
        (&serde_json::json!("RTX"), &serde_json::json!("RTX"))
    );
}

// T26 (design §1): the inventory and `nvidia-smi` must name the same UUID at
// the same PCI address, one for one; any disagreement publishes no UUIDs while
// the digest is still published.
#[test]
fn a_disagreeing_gpu_sample_publishes_no_uuids() {
    let disagreements = [
        // A UUID differs at one address.
        sample(vec![
            smi(0, UUID, 1),
            smi(1, UUID.replace('9', "8").as_str(), 2),
        ]),
        // An address the inventory did not observe.
        sample(vec![smi(0, UUID, 1), smi(1, OTHER_UUID, 3)]),
        // A device the inventory did not observe.
        sample(vec![smi(0, UUID, 1)]),
        // Swapped addresses.
        sample(vec![smi(0, UUID, 2), smi(1, OTHER_UUID, 1)]),
    ];
    for observed in disagreements {
        let published = collect_with(Path::new("/any"), Some(&observed), &|_root| {
            Ok(two_devices())
        })
        .expect("the inventory itself is well formed");
        assert_eq!(published.digest, DIGEST);
        assert!(
            published.physical_gpu_uuids.is_empty(),
            "a disagreement publishes no UUIDs: {observed:?}"
        );
    }
}

// T26 T45: a unified host whose one device `nvidia-smi` also sees publishes the
// same `gpu0` UUID as before, and (ADR 0033 amendment A12) the product name the
// sample reports, which an unsampled publication cannot know.
#[test]
fn a_sampled_single_device_publishes_gpu0_identically() {
    let single = || {
        Ok(inventory_json(serde_json::json!([
            {"physical_gpu_uuid": UUID, "pci_address": "000f:01:00.0",
             "device_minor": 0, "vendor_id": "0x10de", "device_id": "0x2e12"}
        ])))
    };
    let integrated = GpuDevice {
        index: 0,
        uuid: UUID.into(),
        pci_bus_id: "0000000F:01:00.0".into(),
        name: "GB10".into(),
        memory: None,
    };
    let sampled = collect_with(
        Path::new("/any"),
        Some(&sample(vec![integrated])),
        &|_root| single(),
    )
    .unwrap();
    let unsampled = collect_with(Path::new("/any"), None, &|_root| single()).unwrap();
    assert_eq!(
        (&sampled.digest, &sampled.physical_gpu_uuids),
        (&unsampled.digest, &unsampled.physical_gpu_uuids)
    );
    assert_eq!(
        sampled.product_names,
        BTreeMap::from([(0, "GB10".to_owned())])
    );
    assert!(unsampled.product_names.is_empty());
    let document = |published| {
        standalone_config::host_policy(
            &named(&installation()),
            "env-1",
            1 << 40,
            Some(published),
            &HostShape::Unified,
            keystone_config::engine_settings::DEFAULT_ENGINE_PORTS,
        )
    };
    let mut named_gpu = document(&sampled);
    let gpu0 = &mut named_gpu["resource_policy"]["devices"]["gpu0"];
    assert_eq!(gpu0["physical_gpu_uuid"], UUID);
    assert_eq!(gpu0["product_name"], "GB10");
    gpu0.as_object_mut().unwrap().remove("product_name");
    assert_eq!(named_gpu, document(&unsampled));
    // The published name resolves as the host's device product.
    let policy = keystone_config::effective::normalize_host_policy(&document(&sampled)).unwrap();
    assert_eq!(policy.devices["gpu0"].product_name.as_deref(), Some("GB10"));
}

// T26 (design §1, carried must-do): on a unified host (GB10) whose one device
// `nvidia-smi` reports at another PCI address, or under another UUID, than the
// inventory collector, no UUID is published, but the host is not broken: the
// digest is still published, its policy still resolves a deployment, and a
// vLLM launch keeps the agent's own device namespace (a lone unified device
// is never pinned), exactly as on a host that published no UUID.
#[test]
fn a_unified_host_whose_sample_disagrees_publishes_no_uuid_and_still_resolves() {
    let single = || {
        Ok(inventory_json(serde_json::json!([
            {"physical_gpu_uuid": UUID, "pci_address": "000f:01:00.0",
             "device_minor": 0, "vendor_id": "0x10de", "device_id": "0x2e12"}
        ])))
    };
    let integrated = |uuid: &str, bus: &str| GpuDevice {
        index: 0,
        uuid: uuid.into(),
        pci_bus_id: bus.into(),
        name: "GB10".into(),
        memory: None,
    };
    for disagreeing in [
        integrated(UUID, "00000000:01:00.0"),
        integrated(OTHER_UUID, "0000000F:01:00.0"),
    ] {
        let observed = sample(vec![disagreeing]);
        assert_eq!(
            keystone_agent::gpu_memory::shape(&keystone_agent::gpu_memory::GpuObservation::Sample(
                observed.clone()
            )),
            Ok(HostShape::Unified)
        );
        let published = collect_with(Path::new("/any"), Some(&observed), &|_root| single())
            .expect("the inventory itself is well formed");
        assert_eq!(published.digest, DIGEST);
        assert!(published.physical_gpu_uuids.is_empty(), "{observed:?}");
        let host = standalone_config::host_policy(
            &named(&installation()),
            "env-1",
            1 << 40,
            Some(&published),
            &HostShape::Unified,
            keystone_config::engine_settings::DEFAULT_ENGINE_PORTS,
        );
        assert_eq!(host["device_inventory_digest"], DIGEST);
        assert!(host["resource_policy"]["devices"]["gpu0"]["physical_gpu_uuid"].is_null());
        let mut vllm = installation();
        vllm.engine = Engine::Vllm;
        let effective = keystone_config::effective::resolve_effective(
            &standalone_config::deployment_document(
                "m",
                "m",
                &keystone_config::effective::ModelSource::Local {
                    path: "/srv/models/m".into(),
                },
                &keystone_cli::standalone_config::TemplateMemory::Unified {
                    capacity_bytes: 1 << 40,
                },
                standalone_config::DEFAULT_REQUEST_DEADLINE,
                true,
                "local",
            )
            .expect("the unified template"),
            &standalone_config::host_policy(
                &named(&vllm),
                "env-1",
                1 << 40,
                Some(&published),
                &HostShape::Unified,
                keystone_config::engine_settings::DEFAULT_ENGINE_PORTS,
            ),
        )
        .expect("the host without a UUID still resolves");
        assert_eq!(effective.cuda_namespace(), Ok(None));
    }
}

// T14 T22 T37 T45: remote hosts fill missing placement evidence (and, ADR 0033
// amendment A12, each device's product name) without changing their enrolled
// name, other devices, or explicit administrator pins.
#[test]
fn remote_host_publication_preserves_aliases_and_explicit_pins() {
    let publication = keystone_cli::device_inventory::InventoryPublication {
        host_id: "kernel-host".into(),
        digest: DIGEST.into(),
        physical_gpu_uuids: BTreeMap::from([(0, UUID.into())]),
        product_names: BTreeMap::from([(0, "NVIDIA GB10".into())]),
    };
    let mut host = serde_json::json!({
        "name": "gpu-box",
        "resource_policy": {"devices": {"gpu0": {"memory_domain": "unified"}, "gpu1": {"memory_domain": "unified"}}}
    });
    let original = host.clone();
    keystone_cli::device_inventory::publish_host(&mut host, None);
    assert_eq!(host, original, "failed observation cannot invent evidence");
    keystone_cli::device_inventory::publish_host(&mut host, Some(&publication));
    assert_eq!(host["name"], "gpu-box");
    assert_eq!(host["device_inventory_digest"], DIGEST);
    assert_eq!(
        host["resource_policy"]["devices"]["gpu0"]["physical_gpu_uuid"],
        UUID
    );
    assert_eq!(
        host["resource_policy"]["devices"]["gpu0"]["product_name"],
        "NVIDIA GB10"
    );
    assert!(host["resource_policy"]["devices"]["gpu1"]
        .get("physical_gpu_uuid")
        .is_none());
    assert!(host["resource_policy"]["devices"]["gpu1"]
        .get("product_name")
        .is_none());
    host["device_inventory_digest"] = serde_json::json!("explicit-pin");
    host["resource_policy"]["devices"]["gpu0"]["physical_gpu_uuid"] =
        serde_json::json!("explicit-uuid");
    host["resource_policy"]["devices"]["gpu0"]["product_name"] = serde_json::json!("Stated GPU");
    let pinned = host.clone();
    keystone_cli::device_inventory::publish_host(&mut host, Some(&publication));
    assert_eq!(
        host, pinned,
        "pins must be checked, never silently replaced"
    );
}

// T14 T22: adding an engine must not discard the boot's placement evidence.
// A changed explicit pin must still reach the profiles-only rejection.
#[test]
fn engine_reload_retains_boot_evidence_and_exposes_explicit_pin_changes() {
    let original = serde_json::json!({
        "name": "gpu-box", "runtime_profiles": {},
        "resource_policy": {"devices": {"gpu0": {"memory_domain": "unified"}}}
    });
    let mut running = original.clone();
    keystone_cli::device_inventory::publish_host(
        &mut running,
        Some(&keystone_cli::device_inventory::InventoryPublication {
            host_id: "kernel-host".into(),
            digest: DIGEST.into(),
            physical_gpu_uuids: BTreeMap::from([(0, UUID.into())]),
            product_names: BTreeMap::from([(0, "NVIDIA GB10".into())]),
        }),
    );
    let mut reloaded = original;
    reloaded["runtime_profiles"] = serde_json::json!({"sglang": {"engine": "sglang"}});
    keystone_config::engine_settings::carry_start_settings(&running, &mut reloaded);
    assert!(keystone_config::registration::only_profiles_differ(
        &running, &reloaded
    ));
    reloaded["device_inventory_digest"] = serde_json::json!("changed-pin");
    keystone_config::engine_settings::carry_start_settings(&running, &mut reloaded);
    assert!(!keystone_config::registration::only_profiles_differ(
        &running, &reloaded
    ));
}
