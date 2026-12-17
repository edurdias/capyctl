//! Shared frozen native recipe construction for embedded and remote host execution.
//! Both callers supply already-resolved local policy; this grants no launch authority.
use crate::sglang::pinned::NATIVE_SGLANG_CONTRACT;
use crate::traits::RuntimeError;
use keystone_config::effective::EffectiveDeployment;
use keystone_config::engine_policy::Engine;
use keystone_domain::launch::{
    LaunchSettings, NativeDeviceSelection, NativeLaunch, NativeLaunchMetadata, SglangLaunchSettings,
};
use sha2::{Digest, Sha256};

pub fn frozen_from_effective(
    effective: &EffectiveDeployment,
    binding_id: &str,
    incarnation: &str,
    endpoint: &str,
    served_name: String,
    inference_ref: String,
    admin_ref: String,
) -> Result<NativeLaunch, RuntimeError> {
    let profile = &effective.profile;
    let declared: &SglangLaunchSettings = match (&profile.engine, &effective.engine_config) {
        (Engine::Sglang, LaunchSettings::Sglang(settings)) => settings,
        _ => {
            return Err(RuntimeError::Uncertain(
                "initialize work does not name the native SGLang engine".into(),
            ));
        }
    };
    // SPEC §§7.5, 8.1–8.2 / ADR 0014 A14: fit and render from one immutable
    // host-local assessment. A state pool that does not fit refuses the launch.
    // ADR 0008: a declared drafter is read where the launch reads it.
    let draft_root = effective
        .model
        .draft
        .as_ref()
        .map(|draft| {
            draft.resolved_path.clone().ok_or_else(|| {
                RuntimeError::Uncertain("initialize work resolves to no drafter directory".into())
            })
        })
        .transpose()?;
    let sizing = keystone_config::context_fit::sglang_sizing_for_launch(
        declared,
        &profile.args,
        effective
            .model
            .resolved_path
            .as_deref()
            .map(std::path::Path::new),
        draft_root.as_deref().map(std::path::Path::new),
    );
    let mut settings = sizing
        .settings()
        .map_err(|reason| RuntimeError::Refused(reason.to_owned()))?
        .clone();
    // ADR 0024 (owner decision 2026-10-03): the parsers chosen by model
    // family from the checkpoint read here, unless the deployment named or
    // turned them off or its extras already pass them. The digest covers them.
    let parsers = keystone_config::parsers::parsers_for_effective(effective);
    (settings.tool_call_parser, settings.reasoning_parser) = parsers
        .map(|parsers| (parsers.tool_call.name, parsers.reasoning.name))
        .unwrap_or_default();
    let settings = &settings;
    // SPEC §3: the launch carries its reviewed logical placement: one device,
    // or (ADR 0035 §4) the GPUs of one host in rank order. The native startup
    // still resolves and corroborates it independently.
    if effective.selected_devices.is_empty() {
        return Err(RuntimeError::Uncertain(
            "initialize work must carry its selected devices".into(),
        ));
    }
    // Discrete GPU design §7 (review decision): with a choice of GPU and no
    // published UUID, the selected GPU is pinned by its PCI-ordered index; one
    // that cannot be pinned either way is refused, never handed every GPU.
    // ADR 0035 §4: on several GPUs, every one by its UUID, or every one by
    // its index when any UUID is missing.
    let namespaces = effective
        .cuda_namespaces()
        .map_err(|_| RuntimeError::Uncertain("the selected GPU cannot be pinned".into()))?;
    let mut selections = Vec::with_capacity(effective.selected_devices.len());
    for (rank, device) in effective.selected_devices.iter().enumerate() {
        let policy = effective.host.devices.get(&device.id).ok_or_else(|| {
            RuntimeError::Uncertain("selected device is not a host device".into())
        })?;
        // The service-authorized physical UUID the guarded launcher sets the
        // child's CUDA namespace from. Absent when the host published no
        // inventory, which leaves the namespace unset and the placement gate
        // fail-closed (runtime/sglang_device.py's guarded-service obligation).
        let cuda_pci_index = match namespaces.as_deref().and_then(|list| list.get(rank)) {
            Some(keystone_config::effective::CudaNamespace::PciIndex(index)) => Some(*index),
            _ => None,
        };
        selections.push(NativeDeviceSelection {
            host_id: effective.host.name.clone(),
            hardware_fingerprint: effective.host.hardware_fingerprint.clone(),
            device_id: device.id.clone(),
            memory_domain: policy.domain.clone(),
            physical_gpu_uuid: policy.physical_gpu_uuid.clone().filter(|_| {
                // ADR 0035 §4: a list is all UUIDs or all indices.
                cuda_pci_index.is_none()
            }),
            cuda_pci_index,
        });
    }
    // SPEC §13.3: a launch needs a directory on disk; an unresolved source is
    // refused rather than invented.
    let checkpoint_root = effective
        .model
        .require_resolved_path()
        .map_err(|_| {
            RuntimeError::Uncertain("initialize work resolves to no checkpoint root".into())
        })?
        .to_owned();
    // The digest covers the drafter's directory too, when there is one.
    let mut digest = Sha256::new();
    digest.update(
        serde_json::to_vec(settings)
            .map_err(|_| RuntimeError::Uncertain("settings encoding failed".into()))?,
    );
    if let Some(draft) = &draft_root {
        digest.update(b"\n");
        digest.update(draft.as_bytes());
    }
    let digest = hex::encode(digest.finalize());
    let metadata = NativeLaunchMetadata {
        engine: "sglang".into(),
        // ADR 0014 §9: no checkpoint recipe pin. The contract names the
        // descriptor shape, and the checkpoint is identified by the
        // deployment's declared fingerprint until WE3 records a digest.
        recipe: NATIVE_SGLANG_CONTRACT.into(),
        checkpoint_revision: effective.model.content_fingerprint.clone(),
        binding_id: binding_id.into(),
        incarnation: incarnation.into(),
        endpoint: format!("http://{}", endpoint),
        served_name,
        rendered_settings_digest: digest,
        // The host's published inventory digest (SPEC §3: reviewed logical
        // placement) travels to the entry so its composition can assert
        // placement against freshly collected inventory. Absent when the host
        // published none, which leaves the gate unasserted and fail-closed.
        placement_digest: effective.host.device_inventory_digest.clone(),
        device: selections[0].clone(),
        // ADR 0035 §4: one GPU keeps its descriptor exactly as before.
        devices: if selections.len() > 1 {
            selections
        } else {
            Vec::new()
        },
    };
    Ok(NativeLaunch::from_frozen_store(
        metadata,
        checkpoint_root,
        profile.executable.clone(),
        inference_ref,
        admin_ref,
        settings.clone(),
    )
    .with_toolchain(profile.cuda_home.clone(), effective.engine_env.values())
    .with_build_ready_bytes(crate::engine_env::build_ready_bytes(effective))
    .with_build_reserve_bytes(crate::engine_env::build_pool_reserve_bytes(
        &effective.host.domains,
    ))
    .with_draft_model(draft_root))
}
