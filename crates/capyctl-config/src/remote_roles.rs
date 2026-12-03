//! SPEC §§3–4, §15: role startup resolves explicit authority, never engines or
//! guessed remote addresses. Parsing is side-effect free.
use crate::{parse_strict, ConfigError, ConfigErrorCode, ConfigKind};
use serde_json::{json, Map, Value};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub state_dir: PathBuf,
    pub identity_dir: PathBuf,
    pub management: SocketAddr,
    /// ADR 0040 §1: `listeners.management.remote`, whether the management
    /// listener may bind off loopback. `--management-remote` and
    /// `CAPYCTL_MANAGEMENT_REMOTE` override it for one run
    /// ([`ServerConfig::with_management`]).
    pub management_remote: bool,
    /// ADR 0040 §1: `listeners.management.public_address`, the origin the
    /// management listener is reached at from off the box, when stated.
    pub management_public_address: Option<String>,
    pub inference: SocketAddr,
    /// Design §9: `listeners.inference.authentication`, `api_key` or the
    /// explicit `none`. `--no-inference-auth` and `CAPYCTL_INFERENCE_AUTH`
    /// override it for one run.
    pub inference_auth: crate::standalone::InferenceAuth,
    pub bootstrap: SocketAddr,
    pub control: SocketAddr,
    pub bootstrap_address: String,
    pub control_address: String,
    pub certificate_name: String,
    /// `shutdown.drain_timeout`: how long a signalled role lets admitted work finish.
    pub drain_timeout: Duration,
    /// SPEC §6.5 (W5): `lifecycle_defaults`, the controller-owned idle policy.
    pub idle: IdleTimeouts,
    /// Owner decision 2026-09-23: `control.heartbeat_suspend_after` and
    /// `control.heartbeat_lost_after`.
    pub heartbeat: HeartbeatTimeouts,
    /// SPEC §10 (W10): `switching.drain_timeout`, how long a switch lets its
    /// victims' accepted requests drain before it fails and they serve again.
    pub switch_drain_timeout: Duration,
    /// SPEC §17 (M80): `observability.timing_header`, whether the router adds
    /// the `x-capyctl-timing` header to inference responses. Off by default.
    pub timing_header: bool,
    /// ADR 0028 §11 (decided 2026-10-06): `groups`, the server's multi-node
    /// group settings.
    pub groups: ServerGroups,
    /// ADR 0037 §12: `observability.tracing`, off unless an endpoint is named
    /// ([`crate::tracing::server_tracing`]). Role-local.
    pub tracing: crate::tracing::ServerTracing,
}
/// SPEC §17 (M80): `observability.timing_header` of a server (or a standalone
/// document's `server:` block). Omitted, off; anything but a boolean is refused.
pub fn timing_header(document: &Value) -> Result<bool, ConfigError> {
    match document
        .get("observability")
        .and_then(|o| o.get("timing_header"))
    {
        None => Ok(false),
        Some(value) => value.as_bool().ok_or_else(|| {
            ConfigError::new(
                ConfigErrorCode::UnsupportedCombination,
                "observability.timing_header",
                "must be true or false",
            )
        }),
    }
}
/// SPEC §10 (W10): the switch drain bound when a server document names none,
/// the same as a role's `shutdown.drain_timeout`.
pub const DEFAULT_SWITCH_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounds on `switching.drain_timeout`: a switch always gives accepted work a
/// moment, and never holds a waiting deployment for more than ten minutes.
pub const MIN_SWITCH_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
pub const MAX_SWITCH_DRAIN_TIMEOUT: Duration = Duration::from_secs(600);
/// SPEC §10 (W10): `switching.drain_timeout` of a server (or a standalone
/// document's `server:` block). Omitted, 30 s; a value outside 1 s to 600 s is
/// refused, never read as the default. A drain that does not finish in time
/// fails the switch; nothing is killed.
pub fn switch_drain_timeout(document: &Value) -> Result<Duration, ConfigError> {
    match document
        .get("switching")
        .and_then(|s| s.get("drain_timeout"))
    {
        None => Ok(DEFAULT_SWITCH_DRAIN_TIMEOUT),
        Some(value) => value
            .as_str()
            .and_then(|text| crate::effective::parse_duration_ms(text).ok())
            .and_then(|ms| u64::try_from(ms).ok())
            .map(Duration::from_millis)
            .filter(|bound| (MIN_SWITCH_DRAIN_TIMEOUT..=MAX_SWITCH_DRAIN_TIMEOUT).contains(bound))
            .ok_or_else(|| {
                ConfigError::new(
                    ConfigErrorCode::InvalidValue,
                    "switching.drain_timeout",
                    format!(
                        "given {}; allowed range: 1s to 600s",
                        crate::setting_overrides::display(value)
                    ),
                )
            }),
    }
}
/// ADR 0028 §11 (decided 2026-10-06): the server's multi-node group
/// settings, `groups` in a server document (`server.groups` in a standalone
/// one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerGroups {
    /// `groups.stall_timeout`: how long a request forwarded to a group's head
    /// may go without a first token before the server probes the head once.
    pub stall_timeout: Duration,
}
impl Default for ServerGroups {
    fn default() -> Self {
        Self {
            stall_timeout: DEFAULT_GROUP_STALL_TIMEOUT,
        }
    }
}
/// ADR 0028 §11 (decided 2026-10-06): the stall timeout when nothing states
/// one.
pub const DEFAULT_GROUP_STALL_TIMEOUT: Duration = Duration::from_secs(120);
/// Bounds on the stall timeout: never zero, which would probe a group for
/// every request, and at most an hour.
pub const MIN_GROUP_STALL_TIMEOUT: Duration = Duration::from_secs(1);
pub const MAX_GROUP_STALL_TIMEOUT: Duration = Duration::from_secs(3600);
/// ADR 0028 §11: the stall timeout's named flag (`capyctl start server`).
pub const GROUP_STALL_TIMEOUT_FLAG: &str = "--group-stall-timeout";
/// ADR 0028 §11: the stall timeout's named variable.
pub const GROUP_STALL_TIMEOUT_ENV: &str = "CAPYCTL_GROUP_STALL_TIMEOUT";
/// ADR 0028 §11: a stall timeout stated as `text` by `name` (its YAML path,
/// flag or variable, which a refusal names). A value outside 1 s to 3600 s,
/// zero included, or one that is not a duration is refused, never read as
/// the default.
pub fn group_stall_timeout_value(name: &str, text: &str) -> Result<Duration, ConfigError> {
    crate::effective::parse_duration_ms(text)
        .ok()
        .and_then(|ms| u64::try_from(ms).ok())
        .map(Duration::from_millis)
        .filter(|timeout| (MIN_GROUP_STALL_TIMEOUT..=MAX_GROUP_STALL_TIMEOUT).contains(timeout))
        .ok_or_else(|| {
            ConfigError::new(
                ConfigErrorCode::InvalidValue,
                name,
                format!("given {text}; allowed range: 1s to 3600s"),
            )
        })
}
/// ADR 0028 §11: `groups` of a server document (or of a standalone
/// document's `server:` block). Omitted, the stall timeout is 120 s.
pub fn server_groups(document: &Value) -> Result<ServerGroups, ConfigError> {
    const PATH: &str = "groups.stall_timeout";
    match document.get("groups").and_then(|g| g.get("stall_timeout")) {
        None => Ok(ServerGroups::default()),
        Some(value) => {
            let text = value.as_str().ok_or_else(|| {
                ConfigError::new(
                    ConfigErrorCode::InvalidValue,
                    PATH,
                    format!(
                        "given {}; allowed range: 1s to 3600s",
                        crate::setting_overrides::display(value)
                    ),
                )
            })?;
            Ok(ServerGroups {
                stall_timeout: group_stall_timeout_value(PATH, text)?,
            })
        }
    }
}
impl ServerGroups {
    /// ADR 0028 §11, owner rule (every setting three ways): the run's
    /// `--group-stall-timeout` (`flag`, already read) wins over
    /// `CAPYCTL_GROUP_STALL_TIMEOUT` (read through `env`; empty is unset),
    /// which wins over the document.
    pub fn with_overrides(
        self,
        flag: Option<Duration>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let stated = match flag {
            Some(flag) => Some(flag),
            None => env(GROUP_STALL_TIMEOUT_ENV)
                .filter(|value| !value.is_empty())
                .map(|value| {
                    group_stall_timeout_value("groups.stall_timeout", &value).map_err(
                        |mut error| {
                            error
                                .detail
                                .push_str(&format!(" (set by {GROUP_STALL_TIMEOUT_ENV})"));
                            error
                        },
                    )
                })
                .transpose()?,
        };
        Ok(stated.map_or(self, |stall_timeout| Self { stall_timeout }))
    }
}
/// Owner decision 2026-09-23: server and host agent exchange heartbeats every
/// second on the control session. After `suspend_after` without hearing from a
/// host the server suspends dispatch to it (accounting kept, nothing
/// released); after `lost_after` it treats the session as lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatTimeouts {
    pub suspend_after: Duration,
    pub lost_after: Duration,
}
/// The fixed heartbeat period (owner decision 2026-09-23).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
pub const DEFAULT_HEARTBEAT_SUSPEND_AFTER: Duration = Duration::from_secs(5);
pub const DEFAULT_HEARTBEAT_LOST_AFTER: Duration = Duration::from_secs(30);
/// Bounds: suspension needs at least two missed heartbeats, so one late frame
/// never suspends a host; neither may be so long that a frozen host holds
/// requests for minutes.
pub const MIN_HEARTBEAT_SUSPEND_AFTER: Duration = Duration::from_secs(2);
pub const MAX_HEARTBEAT_SUSPEND_AFTER: Duration = Duration::from_secs(120);
pub const MIN_HEARTBEAT_LOST_AFTER: Duration = Duration::from_secs(3);
pub const MAX_HEARTBEAT_LOST_AFTER: Duration = Duration::from_secs(600);
impl Default for HeartbeatTimeouts {
    fn default() -> Self {
        Self {
            suspend_after: DEFAULT_HEARTBEAT_SUSPEND_AFTER,
            lost_after: DEFAULT_HEARTBEAT_LOST_AFTER,
        }
    }
}
/// Owner decision 2026-09-23: the heartbeat timeouts of a server document.
/// Omitted, 5 s and 30 s. A value outside its bounds, or a lost bound not
/// beyond the suspend bound, is refused, never read as the default.
pub fn heartbeat_timeouts(document: &Value) -> Result<HeartbeatTimeouts, ConfigError> {
    let read =
        |field: &str, default: Duration, min: Duration, max: Duration, bounds: &str| match document
            .get("control")
            .and_then(|c| c.get(field))
        {
            None => Ok(default),
            Some(value) => value
                .as_str()
                .and_then(|text| crate::effective::parse_duration_ms(text).ok())
                .and_then(|ms| u64::try_from(ms).ok())
                .map(Duration::from_millis)
                .filter(|bound| (min..=max).contains(bound))
                .ok_or_else(|| {
                    ConfigError::new(
                        ConfigErrorCode::InvalidValue,
                        format!("control.{field}"),
                        format!(
                            "given {}; allowed range: {bounds}",
                            crate::setting_overrides::display(value)
                        ),
                    )
                }),
        };
    let timeouts = HeartbeatTimeouts {
        suspend_after: read(
            "heartbeat_suspend_after",
            DEFAULT_HEARTBEAT_SUSPEND_AFTER,
            MIN_HEARTBEAT_SUSPEND_AFTER,
            MAX_HEARTBEAT_SUSPEND_AFTER,
            "2s to 120s",
        )?,
        lost_after: read(
            "heartbeat_lost_after",
            DEFAULT_HEARTBEAT_LOST_AFTER,
            MIN_HEARTBEAT_LOST_AFTER,
            MAX_HEARTBEAT_LOST_AFTER,
            "3s to 600s",
        )?,
    };
    if timeouts.lost_after <= timeouts.suspend_after {
        return Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "control.heartbeat_lost_after",
            "must be longer than control.heartbeat_suspend_after",
        ));
    }
    Ok(timeouts)
}
/// SPEC §6.5 (W5): after `ready_idle_timeout` with nothing in flight a Ready
/// instance parks at its declared tier (a restart-only one stops); after
/// `parked_idle_timeout` a parked instance stops. Omitted, a timer is off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IdleTimeouts {
    pub ready_idle: Option<Duration>,
    pub parked_idle: Option<Duration>,
}
/// The shortest and longest idle timeout a server document may name.
pub const MIN_IDLE_TIMEOUT: Duration = Duration::from_secs(1);
pub const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 3600);
/// SPEC §6.5, §16.1 (W5): `lifecycle_defaults.ready_idle_timeout` and
/// `lifecycle_defaults.parked_idle_timeout` of a server document. A value
/// outside 1 s to 7 days is refused, never read as off.
pub fn idle_timeouts(document: &Value) -> Result<IdleTimeouts, ConfigError> {
    let read = |field: &str| -> Result<Option<Duration>, ConfigError> {
        match document
            .get("lifecycle_defaults")
            .and_then(|d| d.get(field))
        {
            None => Ok(None),
            Some(value) => value
                .as_str()
                .and_then(|text| crate::effective::parse_duration_ms(text).ok())
                .and_then(|ms| u64::try_from(ms).ok())
                .map(Duration::from_millis)
                .filter(|timeout| (MIN_IDLE_TIMEOUT..=MAX_IDLE_TIMEOUT).contains(timeout))
                .map(Some)
                .ok_or_else(|| {
                    ConfigError::new(
                        ConfigErrorCode::InvalidValue,
                        format!("lifecycle_defaults.{field}"),
                        format!(
                            "given {}; allowed range: 1s to 7d",
                            crate::setting_overrides::display(value)
                        ),
                    )
                }),
        }
    };
    Ok(IdleTimeouts {
        ready_idle: read("ready_idle_timeout")?,
        parked_idle: read("parked_idle_timeout")?,
    })
}
#[derive(Debug, Clone)]
pub struct HostConfig {
    pub name: String,
    pub state_dir: PathBuf,
    pub identity_dir: PathBuf,
    pub runtime_dir: PathBuf,
    /// Whether the document names `runtime_dir`. Omitted, the runtime is the
    /// managed `<state_dir>/runtime` the binary writes from its embedded copy
    /// (SPEC §3.3, ADR 0001); declared, capyctl never writes to it.
    pub runtime_dir_declared: bool,
    pub ingress: Option<HostIngress>,
    pub profiles: Map<String, Value>,
    /// Direct document profiles skipped at load; callers emit their warnings
    /// with the document path. Registered warnings come from `EnginesFile::runnable`.
    pub skipped_profiles: Vec<crate::registration::UnknownEngineProfile>,
    /// Registered profiles omitted from publication, with their source and remedy.
    pub skipped_registration_warnings: Vec<String>,
    /// SPEC R01/T49, ADR 0038: historical TensorRT-LLM profiles retained only
    /// for authenticated source publication, never runtime execution.
    pub held_out_profiles: Map<String, Value>,
    /// The period of the agent's engine load reports (`load_report_interval`).
    pub load_report_interval: Duration,
    /// `shutdown.drain_timeout`: how long a signalled role lets admitted work finish.
    pub drain_timeout: Duration,
    /// SPEC §6.5, §10: `lifecycle.activation`, the activation policy of every
    /// deployment that may run on this host ([`host_activation`]).
    pub activation: crate::instances::Activation,
    /// Owner decision 2026-10-20: `engine_logs`, where each launch's redacted
    /// engine output is kept ([`engine_logs`]; `memory` under `retention:
    /// zero`, ADR 0033 §10).
    pub engine_logs: EngineLogs,
    /// ADR 0033 §9: the host's `lmcache` ([`host_lmcache`]).
    pub lmcache: crate::lmcache::HostLmcache,
    /// ADR 0033 §10: the host's `retention` ([`host_retention`]).
    pub retention: crate::lmcache::Retention,
    /// Owner decision 2026-10-22: `engine_telemetry`, whether the engines'
    /// own usage reporting keeps its defaults ([`engine_telemetry`]).
    pub engine_telemetry: EngineTelemetry,
    /// ADR 0037 §7, §12: `observability.tracing`, off unless an endpoint is
    /// named ([`crate::tracing::host_tracing`]). Role-local: never in the
    /// document deployments are resolved against.
    pub tracing: crate::tracing::HostTracing,
    pub document: Value,
    /// Owner decision 2026-09-25: the generic overrides (`--set`,
    /// `CAPYCTL_SET__…`) the host started with. A live reload of the document
    /// applies them again, so the reloaded document is compared with what the
    /// host runs, not with the file alone.
    pub overrides: crate::setting_overrides::SettingOverrides,
}
/// The shutdown drain bound when a role document names none (plan W11).
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest drain bound, so a typo cannot hold a restart for ever.
pub const MAX_DRAIN_TIMEOUT: Duration = Duration::from_secs(600);
/// SPEC §4.3 (owner decision P3), §15.3: the drain bound of a server, host or
/// standalone document, `shutdown.drain_timeout`. Omitted, it is 30 s; a value
/// outside 0 s to 600 s is refused, never read as the default.
pub fn drain_timeout(document: &Value) -> Result<Duration, ConfigError> {
    match document
        .get("shutdown")
        .and_then(|s| s.get("drain_timeout"))
    {
        None => Ok(DEFAULT_DRAIN_TIMEOUT),
        Some(value) => value
            .as_str()
            .and_then(|text| crate::effective::parse_duration_ms(text).ok())
            .and_then(|ms| u64::try_from(ms).ok())
            .map(Duration::from_millis)
            .filter(|bound| *bound <= MAX_DRAIN_TIMEOUT)
            .ok_or_else(|| {
                ConfigError::new(
                    ConfigErrorCode::InvalidValue,
                    "shutdown.drain_timeout",
                    format!(
                        "given {}; allowed range: 0s to 600s",
                        crate::setting_overrides::display(value)
                    ),
                )
            }),
    }
}
/// SPEC §6.5, §10: the activation policy of a host document (or of a
/// standalone document's `host:` block), `lifecycle.activation`. Omitted, it
/// is `on_demand`; `explicit` makes every deployment that may run on the host
/// move only on an operator's action. Any other value is refused by name.
pub fn host_activation(document: &Value) -> Result<crate::instances::Activation, ConfigError> {
    match document.get("lifecycle").and_then(|l| l.get("activation")) {
        None => Ok(crate::instances::Activation::OnDemand),
        Some(value) => crate::instances::Activation::parse(value, "lifecycle.activation"),
    }
}
/// Owner decision 2026-10-20 (SPEC §13.3): where a host keeps each launch's
/// redacted engine output. `files` (the default) writes the private log
/// file, rotated at 16 MiB with two older files kept; `memory` keeps the
/// last 4 MiB in the launch's log writer only, writes no file, and is gone
/// a minute after the engine exits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EngineLogs {
    #[default]
    Files,
    Memory,
}
/// The `engine_logs` of a host document (or of a standalone document's
/// `host:` block). Omitted, it is `files`; any value but `files` or `memory`
/// is refused by name. ADR 0033 §10: under `retention: zero` it is `memory`,
/// and a document that states `engine_logs: files` beside it is refused.
pub fn engine_logs(document: &Value) -> Result<EngineLogs, ConfigError> {
    let stated = match document.get("engine_logs") {
        None => None,
        Some(value) => match value.as_str() {
            Some("files") => Some(EngineLogs::Files),
            Some("memory") => Some(EngineLogs::Memory),
            _ => {
                return Err(ConfigError::new(
                    ConfigErrorCode::InvalidValue,
                    "engine_logs",
                    format!(
                        "given {}; allowed range: files or memory",
                        crate::setting_overrides::display(value)
                    ),
                ))
            }
        },
    };
    match (host_retention(document)?, stated) {
        (crate::lmcache::Retention::Zero, Some(EngineLogs::Files)) => Err(ConfigError::new(
            ConfigErrorCode::UnsupportedCombination,
            "retention",
            "`retention: zero` keeps engine logs in memory, and `engine_logs: files` writes \
             them to disk; remove one of them",
        )),
        (crate::lmcache::Retention::Zero, _) => Ok(EngineLogs::Memory),
        (_, stated) => Ok(stated.unwrap_or_default()),
    }
}
/// ADR 0033 §9: the `lmcache` of a host document (or of a standalone
/// document's `host:` block). Omitted, it is `auto`; any value but `auto` or
/// `off` is refused by name.
pub fn host_lmcache(document: &Value) -> Result<crate::lmcache::HostLmcache, ConfigError> {
    use crate::lmcache::HostLmcache;
    match document.get("lmcache") {
        None => Ok(HostLmcache::Auto),
        Some(value) => match value.as_str() {
            Some("auto") => Ok(HostLmcache::Auto),
            Some("off") => Ok(HostLmcache::Off),
            _ => Err(ConfigError::new(
                ConfigErrorCode::InvalidValue,
                "lmcache",
                format!(
                    "given {}; allowed range: auto or off",
                    crate::setting_overrides::display(value)
                ),
            )),
        },
    }
}
/// ADR 0033 §10: the `retention` of a host document (or of a standalone
/// document's `host:` block). Omitted, it is `standard`; any value but
/// `standard` or `zero` is refused by name.
pub fn host_retention(document: &Value) -> Result<crate::lmcache::Retention, ConfigError> {
    use crate::lmcache::Retention;
    match document.get("retention") {
        None => Ok(Retention::Standard),
        Some(value) => match value.as_str() {
            Some("standard") => Ok(Retention::Standard),
            Some("zero") => Ok(Retention::Zero),
            _ => Err(ConfigError::new(
                ConfigErrorCode::InvalidValue,
                "retention",
                format!(
                    "given {}; allowed range: standard or zero",
                    crate::setting_overrides::display(value)
                ),
            )),
        },
    }
}
/// Owner decision 2026-10-22 (SPEC §13.3): whether the engines a host starts
/// may report their own usage off the host. `off` (the default) starts every
/// engine with its usage-reporting opt-outs set; `allow` leaves each engine's
/// own default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EngineTelemetry {
    #[default]
    Off,
    Allow,
}
/// The `engine_telemetry` of a host document (or of a standalone document's
/// `host:` block). Omitted, it is `off`; any value but `off` or `allow` is
/// refused by name.
pub fn engine_telemetry(document: &Value) -> Result<EngineTelemetry, ConfigError> {
    match document.get("engine_telemetry") {
        None => Ok(EngineTelemetry::Off),
        Some(value) => match value.as_str() {
            Some("off") => Ok(EngineTelemetry::Off),
            Some("allow") => Ok(EngineTelemetry::Allow),
            _ => Err(ConfigError::new(
                ConfigErrorCode::InvalidValue,
                "engine_telemetry",
                format!(
                    "given {}; allowed range: off or allow",
                    crate::setting_overrides::display(value)
                ),
            )),
        },
    }
}
/// The load-report period when a host document names none.
pub const DEFAULT_LOAD_REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// Bounds on `load_report_interval`: frequent enough for placement to see
/// load, never so frequent that scraping becomes the engine's workload.
pub const MIN_LOAD_REPORT_INTERVAL: Duration = Duration::from_millis(250);
pub const MAX_LOAD_REPORT_INTERVAL: Duration = Duration::from_secs(5);
#[derive(Debug, Clone)]
pub struct HostIngress {
    pub bind: SocketAddr,
    pub address: String,
}
/// SPEC §15: cleartext ingress requires an explicitly configured protected link.
pub fn private_ingress_endpoint(address: &str) -> Result<SocketAddr, ConfigError> {
    let socket: SocketAddr = address
        .strip_prefix("http://")
        .ok_or_else(|| invalid("ingress"))?
        .parse()
        .map_err(|_| invalid("ingress"))?;
    let protected = socket.ip().is_loopback()
        || matches!(socket.ip(), std::net::IpAddr::V4(ip) if ip.octets()[0] == 100 && (64..=127).contains(&ip.octets()[1]));
    if !protected || socket.port() == 0 {
        return Err(invalid("ingress"));
    }
    Ok(socket)
}
fn invalid(field: &str) -> ConfigError {
    ConfigError::new(
        ConfigErrorCode::UnsupportedCombination,
        field,
        "invalid or unsupported remote role setting",
    )
}
fn text<'a>(v: &'a Value, field: &str) -> Result<&'a str, ConfigError> {
    v.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid(field))
}
fn path(v: &Value, field: &str) -> Result<PathBuf, ConfigError> {
    let s = text(v, field)?;
    if !s.starts_with('/')
        || s.len() > 4000
        || s.chars().any(char::is_control)
        || s[1..].split('/').any(|p| matches!(p, "" | "." | ".."))
    {
        return Err(invalid(field));
    }
    Ok(PathBuf::from(s))
}
fn listener(v: &Value, name: &str, auth: &str, local: bool) -> Result<SocketAddr, ConfigError> {
    let value = &v["listeners"][name];
    let addr: SocketAddr = text(value, "bind")?
        .parse()
        .map_err(|_| invalid("listeners"))?;
    if text(value, "authentication")? != auth
        || addr.port() == 0
        || addr.ip().is_multicast()
        || (local && !addr.ip().is_loopback())
    {
        return Err(invalid("listeners"));
    }
    // ADR 0040 §1: `remote` and `public_address` belong to the management
    // listener only.
    if name != "management"
        && (value.get("remote").is_some() || value.get("public_address").is_some())
    {
        return Err(invalid("listeners"));
    }
    Ok(addr)
}
/// No two listeners share a port on overlapping addresses (an unspecified
/// address overlaps every address).
fn distinct_listeners(all: &[SocketAddr]) -> Result<(), ConfigError> {
    for (i, a) in all.iter().enumerate() {
        if all[i + 1..].iter().any(|b| {
            a.port() == b.port()
                && (a.ip() == b.ip() || a.ip().is_unspecified() || b.ip().is_unspecified())
        }) {
            return Err(invalid("listeners"));
        }
    }
    Ok(())
}
pub fn endpoint_name(address: &str) -> Result<String, ConfigError> {
    let authority = address
        .strip_prefix("https://")
        .ok_or_else(|| invalid("enrollment"))?;
    let (name, port) = authority
        .rsplit_once(':')
        .ok_or_else(|| invalid("enrollment"))?;
    if name.is_empty()
        || name.len() > 253
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b))
        || port.parse::<u16>().ok().filter(|p| *p != 0).is_none()
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_unspecified() || ip.is_multicast())
    {
        return Err(invalid("enrollment"));
    }
    Ok(name.into())
}
impl ServerConfig {
    pub fn parse(source: &str) -> Result<Self, ConfigError> {
        let v = parse_strict(ConfigKind::Server, source)?;
        let state_dir = path(&v, "state_dir")?;
        let identity_dir = path(&v, "identity_dir")?;
        if identity_dir != state_dir.join("identity") {
            return Err(invalid("identity_dir"));
        }
        // ADR 0040 §1: the management listener stays on loopback unless the
        // document states `remote: true`; `public_address` is an origin.
        let management_block = &v["listeners"]["management"];
        let management_remote =
            crate::standalone::listener_remote(management_block, "listeners.management.remote")
                .map_err(|_| invalid("listeners.management.remote"))?;
        let management_public_address = crate::standalone::listener_public_address(
            management_block,
            "listeners.management.public_address",
        )
        .map_err(|_| invalid("listeners.management.public_address"))?;
        let management = listener(&v, "management", "token", !management_remote)?;
        // Design §9 (owner decision 5): the inference listener is not forced
        // to loopback; it keeps the API key unless the document states the
        // explicit `none` (design §9), and the router's allowlist (SPEC
        // §13.3); engines stay on loopback (ADR 0012).
        let inference_auth = crate::standalone::listener_auth(
            &v["listeners"]["inference"],
            "listeners.inference.authentication",
        )
        .map_err(|_| invalid("listeners"))?;
        let inference = listener(&v, "inference", inference_auth.as_str(), false)?;
        let bootstrap = listener(&v, "bootstrap", "server_tls", false)?;
        let control = listener(&v, "control", "mutual_tls", false)?;
        let listeners = v["listeners"]
            .as_object()
            .ok_or_else(|| invalid("listeners"))?;
        if listeners.len() != 4 {
            return Err(invalid("listeners"));
        }
        distinct_listeners(&[management, inference, bootstrap, control])?;
        let bootstrap_address = text(&v["enrollment"], "bootstrap_address")?.to_owned();
        let control_address = text(&v["enrollment"], "control_address")?.to_owned();
        let certificate_name = endpoint_name(&bootstrap_address)?;
        if endpoint_name(&control_address)? != certificate_name
            || bootstrap_address == control_address
        {
            return Err(invalid("enrollment"));
        }
        Ok(Self {
            state_dir,
            identity_dir,
            management,
            management_remote,
            management_public_address,
            inference,
            inference_auth,
            bootstrap,
            control,
            bootstrap_address,
            control_address,
            certificate_name,
            drain_timeout: drain_timeout(&v)?,
            idle: idle_timeouts(&v)?,
            heartbeat: heartbeat_timeouts(&v)?,
            switch_drain_timeout: switch_drain_timeout(&v)?,
            timing_header: timing_header(&v)?,
            tracing: crate::tracing::server_tracing(&v)?,
            groups: server_groups(&v)?,
        })
    }
    /// ADR 0028 §11: the stall timeout this run uses, `flag` > the variable
    /// read through `env` > the document ([`ServerGroups::with_overrides`]).
    pub fn with_group_stall_timeout(
        mut self,
        flag: Option<Duration>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        self.groups = self.groups.with_overrides(flag, env)?;
        Ok(self)
    }
    /// Design §9: `--listen` replaces the inference bind for one run. The
    /// address follows the document's rule
    /// ([`crate::standalone::inference_address`]) and must not collide with
    /// another listener.
    /// Final review I8-bis: the state directory this run uses when
    /// `--state-dir` or `CAPYCTL_STATE_DIR` overrides the document's, with the
    /// identity directory it implies (`<state_dir>/identity`).
    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.identity_dir = state_dir.join("identity");
        self.state_dir = state_dir;
        self
    }
    /// Final review I8, ADR 0040 §1: the management listener this run serves
    /// on. `address` (`--management-listen` or `CAPYCTL_MANAGEMENT_ADDR`)
    /// replaces the document's bind and `remote` (`--management-remote` or
    /// `CAPYCTL_MANAGEMENT_REMOTE`) its `remote`. The bind is on loopback
    /// unless this run's `remote` is set, has a non-zero port, and no other
    /// server listener shares it.
    pub fn with_management(
        mut self,
        address: Option<SocketAddr>,
        remote: Option<bool>,
    ) -> Result<Self, ConfigError> {
        let remote = remote.unwrap_or(self.management_remote);
        let address = address.unwrap_or(self.management);
        crate::standalone::management_address(&address.to_string(), remote)
            .ok_or_else(|| invalid("listeners"))?;
        distinct_listeners(&[address, self.inference, self.bootstrap, self.control])?;
        self.management = address;
        self.management_remote = remote;
        Ok(self)
    }
    pub fn with_inference(mut self, address: SocketAddr) -> Result<Self, ConfigError> {
        crate::standalone::inference_address(&address.to_string())
            .ok_or_else(|| invalid("listeners"))?;
        distinct_listeners(&[self.management, address, self.bootstrap, self.control])?;
        self.inference = address;
        Ok(self)
    }
    pub fn template(root: &Path) -> String {
        // JSON is a strict YAML subset and quotes every generated path safely.
        serde_json::to_string_pretty(&json!({
            "schema_version":1,"kind":"server","name":"capyctl-server",
            "state_dir":root,"identity_dir":root.join("identity"),
            "listeners":{
                "management":{"bind":"127.0.0.1:7443","authentication":"token"},
                // Design §9 (owner decision 5): as standalone.
                "inference":{"bind":crate::standalone::DEFAULT_INFERENCE_BIND,"authentication":"api_key"},
                "bootstrap":{"bind":"127.0.0.1:7444","authentication":"server_tls"},
                "control":{"bind":"127.0.0.1:7445","authentication":"mutual_tls"}},
            "enrollment":{"bootstrap_address":"https://127.0.0.1:7444","control_address":"https://127.0.0.1:7445"}
        })).expect("serializable role template")
    }
}
impl HostConfig {
    /// Final review I8-bis: as [`ServerConfig::with_state_dir`]. A runtime
    /// directory the document does not name follows the state directory, and
    /// the held document states the directories this run uses.
    pub fn with_state_dir(mut self, state_dir: PathBuf) -> Self {
        self.identity_dir = state_dir.join("identity");
        if !self.runtime_dir_declared {
            self.runtime_dir = state_dir.join("runtime");
        }
        self.document["state_dir"] = Value::String(state_dir.to_string_lossy().into_owned());
        self.document["identity_dir"] =
            Value::String(self.identity_dir.to_string_lossy().into_owned());
        self.state_dir = state_dir;
        self
    }
    pub fn parse(source: &str) -> Result<Self, ConfigError> {
        let document = parse_strict(ConfigKind::Host, source)?;
        let state_dir = path(&document, "state_dir")?;
        let identity_dir = path(&document, "identity_dir")?;
        if identity_dir != state_dir.join("identity") {
            return Err(invalid("identity_dir"));
        }
        let runtime_dir_declared = document.get("runtime_dir").is_some();
        let runtime_dir = if runtime_dir_declared {
            path(&document, "runtime_dir")?
        } else {
            state_dir.join("runtime")
        };
        let ingress = document
            .get("ingress")
            .map(|v| {
                if text(v, "transport")? != "trusted_private_link" {
                    return Err(invalid("ingress"));
                }
                let address = text(v, "address")?.to_owned();
                let bind = private_ingress_endpoint(&address)?;
                if text(v, "bind")?.parse::<SocketAddr>().ok() != Some(bind) {
                    return Err(invalid("ingress"));
                }
                Ok(HostIngress { bind, address })
            })
            .transpose()?;
        let name = text(&document, "name")?.to_owned();
        if name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(invalid("name"));
        }
        // Owner decision 2026-09-25: the model store may be omitted (the role
        // fills `~/models`, `CAPYCTL_MODELS_ROOT` or `--models-root` through
        // `crate::model_settings` before publishing); stated, it is a path.
        if document.get("model_store").is_some() {
            path(&document["model_store"], "path")?;
        }
        let profiles = match document.get("runtime_profiles") {
            None => Map::new(),
            Some(v) => v
                .as_object()
                .cloned()
                .ok_or_else(|| invalid("runtime_profiles"))?,
        };
        let publication_error = |field: String, rule: String| {
            ConfigError::new(ConfigErrorCode::UnsupportedCombination, field, rule)
        };
        if profiles.len() > crate::registration::MAX_PUBLISHED_ITEMS {
            return Err(publication_error(
                "runtime_profiles".into(),
                "at most 128 profiles may be published by one host".into(),
            ));
        }
        for (name, profile) in &profiles {
            if !crate::registration::valid_published_name(name) {
                return Err(publication_error(
                    format!("runtime_profiles.{name}"),
                    "profile names must contain 1-256 ASCII letters, digits or `-_.:/`".into(),
                ));
            }
            let fingerprint = profile["build_fingerprint"].as_str().unwrap_or("unknown");
            crate::custom::validate_build_fingerprint(fingerprint, 256, false).map_err(|rule| {
                publication_error(format!("runtime_profiles.{name}.build_fingerprint"), rule)
            })?;
        }
        if let Some(domains) = document["resource_policy"]["domains"].as_object() {
            if domains.len() > crate::registration::MAX_PUBLISHED_ITEMS {
                return Err(publication_error(
                    "resource_policy.domains".into(),
                    "at most 128 domains may be published by one host".into(),
                ));
            }
            for (name, domain) in domains {
                for (field, value) in [
                    (
                        format!("resource_policy.domains.{name}"),
                        Some(name.as_str()),
                    ),
                    (
                        format!("resource_policy.domains.{name}.device"),
                        domain["device"].as_str(),
                    ),
                ] {
                    if value.is_some_and(|value| !crate::registration::valid_published_name(value))
                    {
                        return Err(publication_error(
                            field,
                            "published identifiers must contain 1-256 ASCII letters, digits or `-_.:/`".into(),
                        ));
                    }
                }
            }
        }
        if document.to_string().len() > crate::registration::MAX_PUBLISHED_BYTES {
            return Err(ConfigError::new(
                ConfigErrorCode::UnsupportedCombination,
                "host",
                "the published host document must be at most 32768 bytes",
            ));
        }
        let load_report_interval = match document.get("load_report_interval") {
            None => DEFAULT_LOAD_REPORT_INTERVAL,
            Some(value) => value
                .as_str()
                .and_then(|text| crate::effective::parse_duration_ms(text).ok())
                .and_then(|ms| u64::try_from(ms).ok())
                .map(Duration::from_millis)
                .filter(|period| {
                    (MIN_LOAD_REPORT_INTERVAL..=MAX_LOAD_REPORT_INTERVAL).contains(period)
                })
                .ok_or_else(|| {
                    ConfigError::new(
                        ConfigErrorCode::InvalidValue,
                        "load_report_interval",
                        format!(
                            "given {}; allowed range: 250ms to 5s",
                            crate::setting_overrides::display(value)
                        ),
                    )
                })?,
        };
        Ok(Self {
            name,
            state_dir,
            identity_dir,
            runtime_dir,
            runtime_dir_declared,
            ingress,
            profiles,
            skipped_profiles: Vec::new(),
            skipped_registration_warnings: Vec::new(),
            held_out_profiles: Map::new(),
            load_report_interval,
            drain_timeout: drain_timeout(&document)?,
            activation: host_activation(&document)?,
            engine_logs: engine_logs(&document)?,
            lmcache: host_lmcache(&document)?,
            retention: host_retention(&document)?,
            engine_telemetry: engine_telemetry(&document)?,
            tracing: crate::tracing::host_tracing(&document)?,
            document,
            overrides: crate::setting_overrides::SettingOverrides::none(ConfigKind::Host),
        })
    }
    /// Owner decision 2026-09-25: state the host's models directory and
    /// model-source policy in its document, resolved by the shared rule
    /// (`crate::model_settings`, flag > environment > document > default:
    /// `~/models` from `home`, downloads under `<model_store>/sources`), so the
    /// document the host publishes is the one it enforces.
    pub fn with_models(
        mut self,
        flags: &crate::model_settings::ModelOverrides,
        env: &crate::model_settings::ModelOverrides,
        home: Option<&Path>,
    ) -> Result<Self, ConfigError> {
        crate::model_settings::apply(
            &mut self.document,
            flags,
            env,
            crate::model_settings::default_models_root(home).as_deref(),
        )?;
        Ok(self)
    }
    /// Owner rule 2026-09-25 (every setting three ways, standalone is a
    /// server plus one host): apply the host's engine settings, resolved
    /// flag > environment > document > default
    /// (`crate::engine_settings`), to its document before it is published:
    /// the runtime directory, the engines' port range and the `local_engine`
    /// executables as the `local` runtime profiles. `probe` reads an
    /// executable's version (ADR 0038 §2: with TensorRT-LLM's companion
    /// versions) when no fingerprint is stated.
    pub fn with_engines(
        self,
        flags: &crate::engine_settings::EngineOverrides,
        env: &crate::engine_settings::EngineOverrides,
        probe: &dyn Fn(
            crate::engine_policy::Engine,
            &Path,
        ) -> Result<crate::registration::CheckedVersion, String>,
    ) -> Result<Self, ConfigError> {
        let stated = crate::engine_settings::EngineOverrides::from_document(&self.document)?;
        let settings = crate::engine_settings::resolve(flags, env, &stated);
        // SPEC R01/T49, ADR 0038 amendment: explicit local settings are an
        // action gate, unlike historical profiles. Refuse before any probe
        // or stated fingerprint can bypass the holdout.
        if settings.tensorrt_llm.is_some() {
            crate::registration::check_release_availability(
                crate::engine_policy::Engine::TensorrtLlm,
            )
            .map_err(|mut error| {
                let name = if settings.vllm.is_some()
                    || settings.sglang.is_some()
                    || settings.tensorfold.is_some()
                    || settings.llamacpp.is_some()
                {
                    "local-tensorrt-llm"
                } else {
                    "local"
                };
                error.path = format!("runtime_profiles.{name}.engine");
                error
            })?;
        }
        let overrides = self.overrides;
        let skipped_profiles = self.skipped_profiles;
        let skipped_registration_warnings = self.skipped_registration_warnings;
        let held_out_profiles = self.held_out_profiles;
        let mut document = self.document;
        crate::engine_settings::apply_to_host(&mut document, &settings, probe)?;
        let mut config = Self::parse(&document.to_string())?;
        config.overrides = overrides;
        config.skipped_profiles = skipped_profiles;
        config.skipped_registration_warnings = skipped_registration_warnings;
        config.held_out_profiles = held_out_profiles;
        Ok(config)
    }
    /// SPEC R01/T49, ADR 0038: publish historical TensorRT-LLM profiles so a
    /// deployment naming one receives the release refusal rather than a
    /// missing-profile error. Runtime consumers filter this source document.
    pub fn publication_document(&self) -> Value {
        let mut document = self.document.clone();
        if !self.held_out_profiles.is_empty() {
            let profiles = document
                .as_object_mut()
                .expect("a parsed host is a mapping")
                .entry("runtime_profiles")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .expect("a parsed host's runtime_profiles is a mapping");
            for (name, profile) in &self.held_out_profiles {
                profiles.insert(name.clone(), profile.clone());
            }
        }
        document
    }
    pub fn template(root: &Path) -> String {
        serde_json::to_string_pretty(&json!({
            "schema_version":1,"kind":"host","name":"capyctl-host",
            "state_dir":root,"identity_dir":root.join("identity"),
            "model_store":{"path":root.join("models")},"runtime_profiles":{}
        }))
        .expect("serializable role template")
    }
    /// ADR 0018 amendment A4: merge registered engines from the host's state
    /// directory. The role document itself is never rewritten.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            ConfigError::new(
                ConfigErrorCode::Io,
                path.display().to_string(),
                e.to_string(),
            )
        })?;
        let config = Self::parse(&text)?;
        Self::load_with_engines(path, &crate::registration::engines_path(&config.state_dir))
    }
    /// As [`HostConfig::load`], with the effective state-local engines file
    /// named explicitly by the caller (ADR 0018 amendment A4).
    pub fn load_with_engines(path: &Path, engines: &Path) -> Result<Self, ConfigError> {
        Self::load_with_overrides(
            path,
            engines,
            &crate::setting_overrides::SettingOverrides::none(ConfigKind::Host),
        )
    }
    /// As [`HostConfig::load_with_engines`], with this run's generic
    /// overrides (owner decision 2026-09-25: `--set` > `CAPYCTL_SET__…` > YAML)
    /// applied to the document before it is validated, exactly as if the
    /// file stated them.
    pub fn load_with_overrides(
        path: &Path,
        engines: &Path,
        overrides: &crate::setting_overrides::SettingOverrides,
    ) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            ConfigError::new(
                ConfigErrorCode::Io,
                path.display().to_string(),
                e.to_string(),
            )
        })?;
        let document = crate::parse_document(&text)?;
        let mut document = overrides.apply_and_validate(document)?;
        let mut held_out_profiles: Map<String, Value> = document
            .get("runtime_profiles")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, profile)| profile["engine"].as_str() == Some("tensorrt-llm"))
            .map(|(name, profile)| (name.clone(), profile.clone()))
            .collect();
        let skipped_profiles = crate::registration::filter_runtime_profiles(&mut document);
        // ADR 0031 amendment A1: custom-engines.yaml beside it too.
        let mut engines = crate::registration::EnginesFile::load_with_custom(engines)?;
        let mut skipped_registration_warnings = Vec::new();
        engines.profiles.retain(|name, profile| {
            let fingerprint = profile["build_fingerprint"].as_str().unwrap_or("unknown");
            let publishable = crate::registration::valid_published_name(name)
                && crate::custom::validate_build_fingerprint(fingerprint, 256, false).is_ok();
            if !publishable {
                let source = if profile["engine"].as_str() == Some("custom") {
                    crate::registration::custom_engines_beside(&engines.path)
                } else {
                    engines.path.clone()
                };
                skipped_registration_warnings.push(format!(
                    "warning: {}: profile {name} is skipped and not published because its name or build_fingerprint is not publishable; remove and register it again with an ASCII version",
                    source.display()
                ));
            }
            publishable
        });
        for (name, profile) in &engines.profiles {
            if profile["engine"].as_str() == Some("tensorrt-llm") {
                held_out_profiles
                    .entry(name.clone())
                    .or_insert_with(|| profile.clone());
            }
        }
        crate::registration::merge_into_host(&mut document, &engines)?;
        let mut config = Self::parse(&document.to_string()).map_err(|e| overrides.annotate(e))?;
        config.overrides = overrides.clone();
        config.skipped_profiles = skipped_profiles;
        config.skipped_registration_warnings = skipped_registration_warnings;
        config.held_out_profiles = held_out_profiles;
        Ok(config)
    }
}
