//! Output plumbing: stdout carries results/IDs, stderr carries diagnostics,
//! `--format json` (or the older `--output json`) selects machine mode, and
//! stable exit codes per design §7. Record views print tables otherwise
//! (see `table`).

use std::fmt;

use crate::grammar::CliError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitCode(pub i32);

impl ExitCode {
    pub const SUCCESS: Self = Self(0);
    pub const INVALID_CONFIG: Self = Self(2);
    pub const UNAUTHORIZED: Self = Self(3);
    pub const INSUFFICIENT_RESOURCES: Self = Self(4);
    pub const UNSUPPORTED: Self = Self(5);
    pub const UNRECONCILED: Self = Self(6);
    pub const DEVICE_CONFLICT: Self = Self(7);
    pub const CATEGORY_LIMIT: Self = Self(8);
    pub const ACTIVATION_TIMEOUT: Self = Self(10);
    pub const TOPOLOGY_UNKNOWN: Self = Self(11);
    pub const NO_SAFE_ESTIMATE: Self = Self(12);
    /// Store/I-O/runtime-boot failures: never masquerade as invalid config (F1 design §4).
    pub const INTERNAL: Self = Self(13);
    /// SPEC §4.1, ADR 0016: the controller answered that this host's
    /// certificate is revoked. The host role exits instead of reconnecting;
    /// its engines keep running for `join host --recover` to re-prove. The
    /// packaged units do not restart on it (`RestartPreventExitStatus`).
    pub const HOST_REVOKED: Self = Self(14);
    /// Owner decision 2026-09-25: no allowed host is eligible for placement
    /// (drain-only after version skew, draining, revoked, offline). A CLI
    /// command's exit, never a role's, so no unit lists it.
    pub const HOST_INELIGIBLE: Self = Self(15);
    /// ADR 0018 §6: engine registration's closed codes (9 stays unused).
    pub const ENGINE_NOT_FOUND: Self = Self(16);
    pub const ENGINE_UNSUPPORTED: Self = Self(17);
    pub const ENGINE_VERSION_FAILED: Self = Self(18);
    pub const PROFILE_EXISTS: Self = Self(19);
    pub const PROFILE_IN_USE: Self = Self(20);
    pub const PUBLISH_REJECTED: Self = Self(21);
    pub const AGENT_UNREACHABLE: Self = Self(22);
    pub const NOT_INTERACTIVE: Self = Self(23);
    /// ADR 0018 §7: a deploy named a runtime profile no allowed host
    /// publishes; nothing was stored.
    pub const PROFILE_NOT_PUBLISHED: Self = Self(24);
    /// SPEC §6.4: a start refused while the deployment's stop is still
    /// settling; retrying shortly, or `start --wait`, succeeds.
    pub const STILL_STOPPING: Self = Self(25);
    /// ADR 0023 §2: TensorFold's build toolchain is not on the engine's
    /// closed PATH; nothing was written.
    pub const TOOLCHAIN_MISSING: Self = Self(26);
    /// ADR 0031 §10: `engine add --custom` refused the manifest (unreadable,
    /// too large, not closed, a placeholder misused, a bad `health`, `idle`
    /// or `environment`); nothing was written.
    pub const CUSTOM_MANIFEST_INVALID: Self = Self(27);
    /// Issue #360: read-only preflight cannot determine startup acceptance here.
    /// Unlike UNRECONCILED, retrying alone does not promise better evidence.
    pub const PREFLIGHT_UNAVAILABLE: Self = Self(28);
}

impl From<ExitCode> for u8 {
    fn from(code: ExitCode) -> Self {
        code.0 as u8
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationError {
    InvalidConfig,
    Unauthorized,
    InsufficientResources,
    Unsupported,
    Unreconciled,
    DeviceConflict,
    CategoryLimit,
    ActivationTimeout,
    TopologyUnknown,
    NoSafeEstimate,
}

impl OperationError {
    pub const fn exit_code(self) -> ExitCode {
        match self {
            OperationError::InvalidConfig => ExitCode::INVALID_CONFIG,
            OperationError::Unauthorized => ExitCode::UNAUTHORIZED,
            OperationError::InsufficientResources => ExitCode::INSUFFICIENT_RESOURCES,
            OperationError::Unsupported => ExitCode::UNSUPPORTED,
            OperationError::Unreconciled => ExitCode::UNRECONCILED,
            OperationError::DeviceConflict => ExitCode::DEVICE_CONFLICT,
            OperationError::CategoryLimit => ExitCode::CATEGORY_LIMIT,
            OperationError::ActivationTimeout => ExitCode::ACTIVATION_TIMEOUT,
            OperationError::TopologyUnknown => ExitCode::TOPOLOGY_UNKNOWN,
            OperationError::NoSafeEstimate => ExitCode::NO_SAFE_ESTIMATE,
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            OperationError::InvalidConfig => "invalid_config",
            OperationError::Unauthorized => "unauthorized",
            OperationError::InsufficientResources => "insufficient_resources",
            OperationError::Unsupported => "unsupported",
            OperationError::Unreconciled => "unreconciled",
            OperationError::DeviceConflict => "device_conflict",
            OperationError::CategoryLimit => "category_limit",
            OperationError::ActivationTimeout => "activation_timeout",
            OperationError::TopologyUnknown => "topology_unknown",
            OperationError::NoSafeEstimate => "no_safe_estimate",
        }
    }
}

impl From<OperationError> for ExitCode {
    fn from(err: OperationError) -> Self {
        err.exit_code()
    }
}

impl fmt::Display for OperationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} [{}]", self.code(), self.exit_code().0)
    }
}

/// SPEC §13.2 / T33: the role's durable state (store or host journal) was
/// written by a newer keystone. Exits as unsupported, which service managers are told
/// not to restart: only a newer binary or a restored backup resolves it.
pub const STORE_FROM_NEWER_VERSION: &str = "store_from_newer_version";

/// SPEC §4.1, ADR 0016: the host role stopped because the controller revoked
/// its certificate. Exits with [`ExitCode::HOST_REVOKED`].
pub const HOST_REVOKED: &str = "host_revoked";

/// SPEC §15.2: a standalone role whose state names another host than this
/// machine's hostname refuses to start (existing identity mismatched: fail
/// for recovery). Exits as invalid configuration, which the packaged units do
/// not restart: only the hostname the state was created under heals it.
pub const HOST_NAME_CHANGED: &str = "host_name_changed";
pub const CONTROLLER_OWNED: &str = "controller_owned";

/// Design §11: the discrete GPU closed codes. Resolution and admission report
/// them as a detail prefix (`<code>: ...`) inside a configuration refusal or
/// an operation's reason, so the CLI finds them there to choose the exit.
pub const DEVICE_CODES: &[&str] = &[
    "insufficient_device_memory",
    "device_unobserved",
    "multi_gpu_unsupported",
    // ADR 0035 §13: a model on several GPUs of one host.
    "multi_gpu_mixed_devices",
    "tensor_parallel_indivisible",
    "topology_devices_mismatch",
    "insufficient_gpus",
    "unsupported_gpu_topology",
    "host_backed_unavailable",
    "device_policy_mismatch",
    "missing_system_allocation",
];

/// The CLI classes a closed code may travel under without being the reason.
const GENERIC_CLASSES: &[&str] = &[
    "invalid_config",
    "command_rejected",
    "operation_failed",
    "internal",
    "management_unavailable",
    "insufficient_resources",
    "unsupported",
];

/// What may follow a closed code's name inside a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Named {
    /// The code alone: then a `:` detail prefix or the end of the message.
    Bare,
    /// Always `<code>:<name>` (a port, a field, an item, an environment name).
    Required,
    /// Either form (`group_shape_unsupported`, `group_shape_unsupported:<engine>`).
    Optional,
}

/// ADR 0028 §16: the closed codes of multi-node groups and the exit each
/// takes, or `None` for the codes that appear only in status and
/// `last_error`. Like [`DEVICE_CODES`], they travel as a detail inside a
/// refusal's message as well as on their own. No new exit number.
const GROUP_CODES: &[(&str, Named, Option<ExitCode>)] = &[
    (
        "group_placement_required",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "group_topology_invalid",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "group_profile_mismatch",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "group_checkpoint_mismatch",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "group_model_path_mismatch",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "peer_address_missing",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "peer_address_not_local",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "engine_env_reserved",
        Named::Required,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "engine_env_not_approved",
        Named::Required,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "engine_env_conflict",
        Named::Required,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "rendezvous_ports_exhausted",
        Named::Bare,
        Some(ExitCode::INSUFFICIENT_RESOURCES),
    ),
    (
        "rendezvous_port_in_use",
        Named::Required,
        Some(ExitCode::INSUFFICIENT_RESOURCES),
    ),
    (
        "service_port_in_use",
        Named::Required,
        Some(ExitCode::INSUFFICIENT_RESOURCES),
    ),
    (
        "host_tuning_missing",
        Named::Required,
        Some(ExitCode::INSUFFICIENT_RESOURCES),
    ),
    (
        "group_shape_unsupported",
        Named::Optional,
        Some(ExitCode::UNSUPPORTED),
    ),
    (
        "group_instances_unsupported",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    ("group_drift", Named::Required, Some(ExitCode::UNSUPPORTED)),
    (
        "host_capability_missing:engine_groups",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    // ADR 0030 §1: a host too old to serve decision models.
    (
        "host_capability_missing:decisions",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    // ADR 0036 §1: a host too old to serve embedding models.
    (
        "host_capability_missing:embeddings",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    // ADR 0041 §7: extraction version skew is an unsupported operation.
    (
        "host_capability_missing:extractions",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    // ADR 0031 §9: a host too old to run custom engines.
    (
        "host_capability_missing:custom_engines",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    // ADR 0044 §§3–5 / T58: installer capability, admission and confirmation
    // refusals keep their named reason through management's generic classes.
    (
        "host_capability_missing:engine_install_v1",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    (
        "server_capability_missing:engine_install_v1",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    (
        "engine_install_accounting",
        Named::Bare,
        Some(ExitCode::INTERNAL),
    ),
    (
        "usage_unavailable",
        Named::Bare,
        Some(ExitCode::UNRECONCILED),
    ),
    (
        "installation_busy",
        Named::Bare,
        Some(ExitCode::INSUFFICIENT_RESOURCES),
    ),
    (
        "insufficient_memory_headroom",
        Named::Bare,
        Some(ExitCode::INSUFFICIENT_RESOURCES),
    ),
    (
        "insufficient_disk_headroom",
        Named::Bare,
        Some(ExitCode::INSUFFICIENT_RESOURCES),
    ),
    (
        "installation_in_use",
        Named::Bare,
        Some(ExitCode::PROFILE_IN_USE),
    ),
    (
        "confirmation_stale",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "confirmation_required",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "operation_conflict",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "operation_not_found",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "install_root_unavailable",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "python_unavailable",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "upload_digest_mismatch",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "upload_offset_mismatch",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "uninstall_inventory_limit",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "uninstall_mount_boundary",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "uninstall_root_changed",
        Named::Bare,
        Some(ExitCode::UNRECONCILED),
    ),
    ("outcome_unknown", Named::Bare, Some(ExitCode::UNRECONCILED)),
    (
        "uninstall_preflight_failed",
        Named::Bare,
        Some(ExitCode::UNRECONCILED),
    ),
    (
        "invalid_install_receipt",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "uninstall_interrupted",
        Named::Bare,
        Some(ExitCode::UNRECONCILED),
    ),
    ("input_limit", Named::Bare, Some(ExitCode::INVALID_CONFIG)),
    (
        "invalid_operation_id",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "invalid_engine_install",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    // ADR 0033 §§9, 10, 13, 14: `lmcache: required` where LMCache cannot run
    // (`lmcache_unavailable:<reason>`, any `LmcacheOffReason` code), beside
    // zero retention, or on a host too old for it; `retention: zero` on a
    // host too old to honour it. Refused at resolution, placement or launch.
    (
        "lmcache_unavailable",
        Named::Required,
        Some(ExitCode::UNSUPPORTED),
    ),
    (
        "retention_zero:lmcache",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    (
        "host_capability_missing:lmcache",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    (
        "host_capability_missing:retention",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    // ADR 0035 §§11, 13: a host too old to run a model on several of its
    // GPUs, refused at placement before anything is sent to it.
    (
        "host_capability_missing:local_tensor_parallel",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    // ADR 0039 §§4, 15, 16: a host too old to run TensorFold's native line,
    // and the native line's compaction and disk-writing options under a
    // deployment's or a host's `retention: zero`, refused at resolution or
    // placement as `retention_zero:lmcache` is.
    (
        "host_capability_missing:tensorfold_native",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    (
        "retention_zero:compaction",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    (
        "retention_zero:engine_disk",
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    // ADR 0031 §10: a manifest refused at `engine add` (or a profile's copy
    // refused at role start), and resolution's custom engine refusals.
    (
        "custom_manifest_invalid",
        Named::Bare,
        Some(ExitCode::CUSTOM_MANIFEST_INVALID),
    ),
    (
        "custom_field_unsupported",
        Named::Required,
        Some(ExitCode::INVALID_CONFIG),
    ),
    (
        "custom_placeholder_unset",
        Named::Required,
        Some(ExitCode::INVALID_CONFIG),
    ),
    // ADR 0031 §8: a served name or checkpoint directory that would read as
    // an option, refused at resolution and again at launch.
    (
        "custom_value_invalid",
        Named::Required,
        Some(ExitCode::INVALID_CONFIG),
    ),
    // ADR 0031 Amendment A1: a custom profile without its engine-key
    // reference.
    (
        "custom_credential_ref_missing",
        Named::Bare,
        Some(ExitCode::INVALID_CONFIG),
    ),
    ("custom_listener_exposed", Named::Bare, None),
    // ADR 0039 §14: the custom engine's loopback check under a TensorFold
    // reason; a launch failure, never a refusal with its own exit.
    ("tensorfold_listener_exposed", Named::Bare, None),
    // ADR 0023 §2: an existing code keeps its exit when a configuration
    // refusal carries it (`capability_missing:deep_park`).
    (
        "capability_missing",
        Named::Required,
        Some(ExitCode::UNSUPPORTED),
    ),
    (
        keystone_config::registration::RETIRED_ENGINE_CODE,
        Named::Bare,
        Some(ExitCode::UNSUPPORTED),
    ),
    ("host_tuning_warning", Named::Required, None),
    ("group_member_failed", Named::Bare, None),
    ("group_member_uncertain", Named::Bare, None),
    ("group_wake_mismatch", Named::Bare, None),
    ("wake_mismatch", Named::Bare, None),
    ("wake_reload_failed", Named::Bare, None),
    ("wake_uncertain", Named::Bare, None),
    ("group_stalled", Named::Bare, None),
];

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The length of the closed code `code` (of form `named`) at the start of
/// `text`, its `:<name>` included, or `None` when `text` does not start with
/// it. A name is one or more word characters directly after the colon; a
/// bare code is followed by a `:` detail prefix or nothing.
fn code_at(text: &str, code: &str, named: Named) -> Option<usize> {
    let rest = text.strip_prefix(code)?;
    let name = rest
        .strip_prefix(':')
        .map(|after| after.find(|c: char| !word(c)).unwrap_or(after.len()))
        .filter(|len| *len > 0);
    let bare = rest.is_empty() || (rest.starts_with(':') && name.is_none());
    match (named, name) {
        (Named::Required | Named::Optional, Some(len)) => Some(code.len() + 1 + len),
        (Named::Bare | Named::Optional, None) if bare => Some(code.len()),
        _ => None,
    }
}

/// The first closed code in `message` that decides an exit, as written there
/// (`rendezvous_port_in_use:25000`): a discrete GPU code as a detail prefix
/// (the code as a whole word, directly followed by `:`), or a group code with
/// an exit, as a whole word in its own form. Codes with no exit never decide
/// one.
fn closed_code_in(message: &str) -> Option<&str> {
    let whole = |at: usize| !message[..at].ends_with(word);
    let device = DEVICE_CODES.iter().filter_map(|code| {
        message
            .match_indices(code)
            .find(|(at, _)| whole(*at) && message[at + code.len()..].starts_with(':'))
    });
    let group = GROUP_CODES
        .iter()
        .filter(|(_, _, exit)| exit.is_some())
        .filter_map(|(code, named, _)| {
            message.match_indices(code).find_map(|(at, _)| {
                let len = code_at(&message[at..], code, *named).filter(|_| whole(at))?;
                Some((at, &message[at..at + len]))
            })
        });
    device
        .chain(group)
        .min_by_key(|(at, _)| *at)
        .map(|(_, code)| code)
}

/// ADR 0028 §16: the exit of a closed group code, matched by its prefix
/// when it carries a `:<name>`. `None` for any other code and for the group
/// codes that have no exit.
fn group_exit(code: &str) -> Option<ExitCode> {
    GROUP_CODES
        .iter()
        .find(|(name, named, _)| code_at(code, name, *named) == Some(code.len()))
        .and_then(|(_, _, exit)| *exit)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredError {
    pub code: &'static str,
    pub message: String,
    /// ADR 0046: a server-supplied retry delay (`Retry-After`), in
    /// milliseconds. Only desktop `queue_full` and `desktop_action_limit`
    /// refusals carry one; other errors omit the JSON field.
    pub retry_after_ms: Option<u64>,
}

impl StructuredError {
    pub fn not_yet_implemented(action: &str) -> Self {
        Self {
            code: "not_implemented",
            message: format!(
                "{action} is not yet implemented; role wiring lands with the standalone exit gate"
            ),
            retry_after_ms: None,
        }
    }

    /// Design §11, ADR 0028 §16: the code that decides this refusal's exit. A
    /// generic class (`invalid_config`, `command_rejected`, `operation_failed`,
    /// ...) whose message carries a discrete GPU closed code as a detail
    /// prefix (`<code>: ...`), or a group closed code with an exit, is that
    /// code as written there; any other code is itself.
    pub fn closed_code(&self) -> &str {
        if GENERIC_CLASSES.contains(&self.code) {
            if let Some(code) = closed_code_in(&self.message) {
                return code;
            }
        }
        self.code
    }

    pub fn exit_code(&self) -> ExitCode {
        let code = self.closed_code();
        if let Some(exit) = group_exit(code) {
            return exit;
        }
        match code {
            "preflight_unavailable" => ExitCode::PREFLIGHT_UNAVAILABLE,
            "internal" | "management_unavailable" | "operation_failed" => ExitCode::INTERNAL,
            "invalid_config" | "command_rejected" | "not_found" | "deployment_already_running" => {
                ExitCode::INVALID_CONFIG
            }
            "inference_key_name_invalid"
            | "inference_key_name_in_use"
            | "inference_key_not_found"
            | "inference_key_last"
            | "inference_key_limit"
            | "inference_key_delivery" => ExitCode::INVALID_CONFIG,
            "harness_not_configured"
            | "harness_no_chat_models"
            | "harness_config_conflict"
            | "harness_storage_unsafe" => ExitCode::INVALID_CONFIG,
            "harness_revocation_pending" => ExitCode::UNAUTHORIZED,
            "unauthorized" => ExitCode::UNAUTHORIZED,
            // ADR 0046: a desktop credential the role does not accept.
            "unauthenticated" => ExitCode::UNAUTHORIZED,
            // Discrete GPU design §11: a device domain that cannot hold the
            // allocation uses the existing insufficient-resources exit.
            "insufficient_resources" | "insufficient_device_memory" => {
                ExitCode::INSUFFICIENT_RESOURCES
            }
            // Design §11: a device domain with no fresh observation closes
            // admission there; the insufficient-resources exit. ADR 0035 §13:
            // too few identical GPUs likewise.
            "device_unobserved" | "insufficient_gpus" => ExitCode::INSUFFICIENT_RESOURCES,
            // Design §11: the existing unsupported exit; ADR 0035 §13 adds
            // its resolution refusals.
            "multi_gpu_unsupported"
            | "unsupported_gpu_topology"
            | "host_backed_unavailable"
            | "multi_gpu_mixed_devices"
            | "tensor_parallel_indivisible" => ExitCode::UNSUPPORTED,
            // ADR 0035 §13: `devices` against `topology`, invalid configuration.
            "topology_devices_mismatch" => ExitCode::INVALID_CONFIG,
            // Design §11: the invalid-configuration exit.
            "device_policy_mismatch" | "missing_system_allocation" => ExitCode::INVALID_CONFIG,
            HOST_NAME_CHANGED => ExitCode::INVALID_CONFIG,
            "unreconciled" | CONTROLLER_OWNED => ExitCode::UNRECONCILED,
            "device_conflict" => ExitCode::DEVICE_CONFLICT,
            "category_limit" => ExitCode::CATEGORY_LIMIT,
            "activation_timeout" => ExitCode::ACTIVATION_TIMEOUT,
            "topology_unknown" => ExitCode::TOPOLOGY_UNKNOWN,
            "no_safe_estimate" => ExitCode::NO_SAFE_ESTIMATE,
            HOST_REVOKED => ExitCode::HOST_REVOKED,
            "host_ineligible" => ExitCode::HOST_INELIGIBLE,
            "engine_not_found" => ExitCode::ENGINE_NOT_FOUND,
            "engine_unsupported" => ExitCode::ENGINE_UNSUPPORTED,
            // #198: an installation `engine add` refuses (an editable SGLang).
            "installation_unsupported:editable" => ExitCode::ENGINE_UNSUPPORTED,
            "engine_version_failed" => ExitCode::ENGINE_VERSION_FAILED,
            "profile_exists" => ExitCode::PROFILE_EXISTS,
            "profile_in_use" => ExitCode::PROFILE_IN_USE,
            "publish_rejected" => ExitCode::PUBLISH_REJECTED,
            "agent_unreachable" => ExitCode::AGENT_UNREACHABLE,
            "not_interactive" => ExitCode::NOT_INTERACTIVE,
            "profile_not_published" => ExitCode::PROFILE_NOT_PUBLISHED,
            "still_stopping" => ExitCode::STILL_STOPPING,
            "toolchain_missing" => ExitCode::TOOLCHAIN_MISSING,
            // ADR 0031 §8: the operator answered no at `engine add --custom`.
            "declined" => ExitCode::INVALID_CONFIG,
            // ADR 0023 §2: a park asked of an engine that cannot park.
            "capability_missing" => ExitCode::UNSUPPORTED,
            _ => ExitCode::UNSUPPORTED,
        }
    }

    pub fn to_json(&self) -> String {
        let retry = self
            .retry_after_ms
            .map(|ms| format!(",\"retry_after_ms\":{ms}"))
            .unwrap_or_default();
        format!(
            "{{\"code\":{},\"message\":{}{retry}}}",
            json_string(self.closed_code()),
            json_string(&self.message)
        )
    }
}

impl fmt::Display for StructuredError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "error [{}]: {}", self.closed_code(), self.message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
}

impl OutputFormat {
    pub fn from_flag(flag: &str) -> Option<Self> {
        match flag {
            "json" => Some(OutputFormat::Json),
            "text" => Some(OutputFormat::Text),
            _ => None,
        }
    }

    /// ADR 0021: `--format` (or `--output json`) wins. Otherwise a command
    /// prints text, and a role prints text only when stderr is a terminal,
    /// so the journal, files and pipes get JSON lines.
    pub fn resolve(
        format: Option<&str>,
        output: Option<&str>,
        role: bool,
        stderr_is_terminal: bool,
    ) -> OutputFormat {
        match (format, output) {
            (Some("json"), _) => OutputFormat::Json,
            (Some(_), _) => OutputFormat::Text,
            (None, Some("json")) => OutputFormat::Json,
            _ if role && !stderr_is_terminal => OutputFormat::Json,
            _ => OutputFormat::Text,
        }
    }
}

/// A command's JSON result: indented (two spaces) on a terminal, compact on
/// one line otherwise, so files and pipes keep plain JSON.
pub fn json_result(value: &serde_json::Value, stdout_is_terminal: bool) -> String {
    if stdout_is_terminal {
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    } else {
        value.to_string()
    }
}

/// Prints a command's JSON result on stdout.
pub fn print_json_result(value: &serde_json::Value) {
    println!(
        "{}",
        json_result(value, std::io::IsTerminal::is_terminal(&std::io::stdout()))
    );
}

/// Keep line breaks, but render terminal controls as visible escapes.
pub fn terminal_text<'a>(text: impl Into<std::borrow::Cow<'a, str>>) -> std::borrow::Cow<'a, str> {
    let text = text.into();
    let needs_escape = |character: char| {
        character != '\n'
            && (character.is_control()
                || matches!(character, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    };
    if !text.chars().any(needs_escape) {
        return text;
    }
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if needs_escape(character) {
            escaped.extend(character.escape_default());
        } else {
            escaped.push(character);
        }
    }
    escaped.into()
}

pub fn print_error(err: &StructuredError, format: OutputFormat) {
    match format {
        OutputFormat::Text => eprintln!("{}", terminal_text(err.to_string())),
        OutputFormat::Json => eprintln!("{}", err.to_json()),
    }
}

pub fn exit_code_for_cli_error(err: &CliError) -> ExitCode {
    match err {
        CliError::Clap(_) => ExitCode::INVALID_CONFIG,
    }
}

/// SPEC §9.1 / T21 / ADR 0012 / owner decision P4: human-readable warnings
/// for every deployment and host installation in a status, inspect or list
/// view whose launch exposes vLLM development controls, and for any whose
/// exposure could not be derived. The server derives the mark from effective
/// configuration; this only renders it. Printed to stderr in text mode, so the
/// JSON result on stdout is unchanged.
pub fn development_controls_notices(view: &serde_json::Value) -> Vec<String> {
    let mut notices = Vec::new();
    collect_notices(view, &mut notices);
    notices
}

fn collect_notices(view: &serde_json::Value, notices: &mut Vec<String>) {
    use serde_json::Value;
    match view {
        Value::Array(items) => items.iter().for_each(|item| collect_notices(item, notices)),
        Value::Object(object) => {
            if let Some(hosts) = object.get("hosts") {
                collect_notices(hosts, notices);
            }
            if let Some(deployments) = object.get("deployments") {
                collect_notices(deployments, notices);
            }
            let Some(controls) = object.get("development_controls") else {
                return;
            };
            let label = object
                .get("name")
                .or_else(|| object.get("id"))
                .or_else(|| object.get("host_id"))
                .and_then(Value::as_str)
                .unwrap_or("?");
            if object.contains_key("host_id") {
                let installations = controls["installations"].as_array();
                for installation in installations.into_iter().flatten() {
                    let profile = installation["profile"].as_str().unwrap_or("?");
                    push_notice(
                        &format!("host {label} installation {profile}"),
                        installation,
                        notices,
                    );
                }
                if controls["state"] == "unknown"
                    && installations.is_none_or(|all| all.iter().all(|i| i["state"] != "unknown"))
                {
                    notices.push(format!(
                        "warning: host {label}: development-control exposure is unknown (no readable published configuration)"
                    ));
                }
            } else {
                push_notice(&format!("deployment {label}"), controls, notices);
                // ADR 0013 §6 (W14 per-instance marking): an instance carries the
                // mark of the revision as resolved on its own host. Only a mark
                // that differs from the deployment's is repeated.
                for instance in object
                    .get("instances")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let mark = &instance["development_controls"];
                    if !mark.is_null() && mark != controls {
                        let index = instance["index"].as_u64().unwrap_or(0);
                        push_notice(
                            &format!("deployment {label} instance {index}"),
                            mark,
                            notices,
                        );
                    }
                }
            }
        }
        _ => {}
    }
}

fn push_notice(subject: &str, controls: &serde_json::Value, notices: &mut Vec<String>) {
    let list = |key: &str| {
        controls[key]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    match controls["state"].as_str() {
        Some("exposed") => {
            let deep_park = controls["deep_park"].as_str().unwrap_or("?");
            let source = controls["deep_park_source"].as_str().unwrap_or("host_policy");
            // ADR 0014 §4: an installation's mark applies to the parking
            // deployments launched on it, where sleep mode is derived on.
            let scope = match controls["applies_to"].as_str() {
                Some("parking_deployments") => " for parking deployments",
                _ => "",
            };
            notices.push(format!(
                "warning: {subject} launches{scope} with vLLM development mode on (deep_park {deep_park} ({source}), sleep mode); \
                 exposed controls: {}; mitigations in force: {}; not production-safe; use it on isolated hosts only",
                list("surface"),
                list("mitigations"),
            ));
        }
        Some("unknown") => notices.push(format!(
            "warning: {subject}: development-control exposure is unknown (effective configuration unavailable)"
        )),
        _ => {}
    }
    // Owner decision 2026-09-22 (T21): SGLang exempts `/metrics` from its API
    // key. Accepted, and noted wherever the server derived the mark.
    let surfaces = &controls["unauthenticated_local_surfaces"];
    if surfaces.is_object() {
        let routes = surfaces["surface"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        notices.push(format!(
            "note: {subject} serves {routes} without authentication on its {} listener ({}; a known and accepted limitation)",
            surfaces["listener"].as_str().unwrap_or("?"),
            surfaces["access"].as_str().unwrap_or("?"),
        ));
    }
}

pub fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod format_tests {
    use super::OutputFormat;

    // T50 (ADR 0041 §7): native refusal and old-host refusal preserve their
    // closed codes in text and JSON and both exit as unsupported.
    #[test]
    fn extraction_refusals_keep_their_codes_and_exit() {
        for code in [
            "capability_missing:extractions",
            "host_capability_missing:extractions",
        ] {
            let error = super::StructuredError {
                code: "invalid_config",
                message: format!("{code}: extraction models are unavailable"),
                retry_after_ms: None,
            };
            assert_eq!(error.closed_code(), code);
            assert_eq!(error.exit_code(), super::ExitCode::UNSUPPORTED);
            assert!(error.to_string().contains(code));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&error.to_json()).unwrap()["code"],
                code
            );
        }
    }
    // ADR 0021: a command result is indented on a terminal and one compact
    // line when piped or redirected.
    #[test]
    fn json_result_is_indented_only_on_a_terminal() {
        let value = serde_json::json!({"a": 1, "b": {"c": [1, 2]}});
        assert_eq!(super::json_result(&value, false), value.to_string());
        assert_eq!(
            super::json_result(&value, true),
            serde_json::to_string_pretty(&value).unwrap()
        );
        assert!(super::json_result(&value, true).contains("\n  \"a\": 1"));
    }

    // T02 (ADR 0021): commands never detect; roles follow stderr unless told.
    #[test]
    fn resolve_follows_the_format_rule() {
        use OutputFormat::{Json, Text};
        assert_eq!(OutputFormat::resolve(None, None, false, false), Text);
        assert_eq!(OutputFormat::resolve(None, None, false, true), Text);
        assert_eq!(OutputFormat::resolve(Some("json"), None, false, true), Json);
        assert_eq!(OutputFormat::resolve(None, Some("json"), false, true), Json);
        assert_eq!(
            OutputFormat::resolve(Some("table"), None, false, false),
            Text
        );
        assert_eq!(OutputFormat::resolve(None, None, true, true), Text);
        assert_eq!(OutputFormat::resolve(None, None, true, false), Json);
        assert_eq!(OutputFormat::resolve(Some("text"), None, true, false), Text);
        assert_eq!(OutputFormat::resolve(Some("json"), None, true, true), Json);
    }
}

#[cfg(test)]
mod installer_errors {
    use super::*;

    // T58 / ADR 0044 §§3–5: machine/text errors preserve the installer reason
    // whether it arrived directly or under a management refusal class.
    #[test]
    fn installer_refusals_keep_named_codes_and_existing_exit_classes() {
        for (code, exit) in [
            (
                "host_capability_missing:engine_install_v1",
                ExitCode::UNSUPPORTED,
            ),
            (
                "server_capability_missing:engine_install_v1",
                ExitCode::UNSUPPORTED,
            ),
            ("engine_install_accounting", ExitCode::INTERNAL),
            ("usage_unavailable", ExitCode::UNRECONCILED),
            ("installation_busy", ExitCode::INSUFFICIENT_RESOURCES),
            (
                "insufficient_memory_headroom",
                ExitCode::INSUFFICIENT_RESOURCES,
            ),
            (
                "insufficient_disk_headroom",
                ExitCode::INSUFFICIENT_RESOURCES,
            ),
            ("installation_in_use", ExitCode::PROFILE_IN_USE),
            ("uninstall_inventory_limit", ExitCode::INVALID_CONFIG),
            ("uninstall_mount_boundary", ExitCode::INVALID_CONFIG),
            ("uninstall_root_changed", ExitCode::UNRECONCILED),
            ("uninstall_interrupted", ExitCode::UNRECONCILED),
            ("outcome_unknown", ExitCode::UNRECONCILED),
            ("uninstall_preflight_failed", ExitCode::UNRECONCILED),
            ("invalid_install_receipt", ExitCode::INVALID_CONFIG),
            ("confirmation_stale", ExitCode::INVALID_CONFIG),
            ("confirmation_required", ExitCode::INVALID_CONFIG),
            ("operation_not_found", ExitCode::INVALID_CONFIG),
            ("invalid_engine_install", ExitCode::INVALID_CONFIG),
        ] {
            for class in [code, "command_rejected"] {
                let error = StructuredError {
                    code: class,
                    message: format!("{code}: installer refused"),
                    retry_after_ms: None,
                };
                assert_eq!(error.closed_code(), code);
                assert_eq!(error.exit_code(), exit);
                assert_eq!(
                    serde_json::from_str::<serde_json::Value>(&error.to_json()).unwrap()["code"],
                    code
                );
                assert!(error.to_string().contains(code));
            }
        }
    }
}
