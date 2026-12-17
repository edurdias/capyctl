//! Role wiring for standalone: `start standalone` boots the embedded
//! server+host graph in-process against the engine installation this host
//! actually has, and returns an [`App`] handle over the controller and the
//! durable store. The binary mounts authenticated management and inference
//! separately; the management client uses that API for lifecycle commands.
//!
//! The installation arrives through an [`EngineProvider`] rather than being
//! assembled here. Standalone used to build a vLLM adapter and an exec launcher
//! from environment variables and then discard both, because the coordinator
//! resolves an adapter per binding from the frozen profile; what the environment
//! is actually for is saying which engine this host has, and that is all the
//! provider reports.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use keystone_config::defaults::resolve_startup;
use keystone_config::effective::ModelSource;
use keystone_config::engine_policy::Engine;
pub use keystone_config::model_settings::ModelOverrides;
use keystone_config::schema::ConfigKind;
pub use keystone_config::setting_overrides::SettingOverrides;
use keystone_controller::coordinator::{
    CoordinatorOptions, EngineBindings, OwnedCoordinator, ServiceClock, ServiceObservation as _,
    ToolsFactory,
};
use keystone_controller::{CoordinatorLifecycle, OwnedCoordinatorState, ProfileBindings};
use keystone_launchers::DurableProcessLaunch;
use keystone_store::resource_policy::StoredDeviceRequirement;
use keystone_store::secrets::SecretsKey;
use keystone_store::Store;

use crate::boot_gpu::{BootGpu, GpuSource};
use crate::device_inventory::InventoryPublication;
use crate::host_observation::{system_clock, HostMemoryObservation};
use keystone_agent::gpu_memory::{
    BootClock, BootRetry, GpuObserver, GpuSample, GpuSampler, HostShape,
};

use crate::grammar::Command as CliCommand;
use crate::output::{ExitCode, StructuredError};

/// The provider seam lives in the controller, so a test double can implement it
/// without depending on this binary. It is re-exported here because this is where
/// standalone is wired.
pub use keystone_controller::engine_provider::{
    EngineInstallation, EngineProvider, NamedInstallation, ProviderError, RoleSettings,
};

pub const NOT_IMPLEMENTED_EXIT: ExitCode = ExitCode::UNSUPPORTED;

/// The engine's executable. A host with no engine cannot serve: one of these
/// two (or `--vllm-bin` / `--sglang-bin`, or `host.local_engine`), or a
/// profile registered with `keystone engine add`, must name one. ADR 0018 §5:
/// both set publish two profiles, `local-vllm` and `local-sglang`.
const ENGINE_BIN: &str = keystone_config::engine_settings::VLLM_BIN_ENV;
const SGLANG_BIN: &str = keystone_config::engine_settings::SGLANG_BIN_ENV;
const TENSORFOLD_BIN: &str = keystone_config::engine_settings::TENSORFOLD_BIN_ENV;
const LLAMACPP_BIN: &str = keystone_config::engine_settings::LLAMACPP_BIN_ENV;
/// The directory model weights live under (Spec §7). Optional (owner decision
/// 2026-09-25): `~/models` unless `--models-root`, this variable or
/// `host.model_store.path` names another.
const MODELS_ROOT: &str = keystone_config::model_settings::MODELS_ROOT_ENV;
const KV_CACHE_BYTES: &str = keystone_config::engine_settings::KV_CACHE_ENV;
const ENGINE_FINGERPRINT: &str = keystone_config::engine_settings::ENGINE_FINGERPRINT_ENV;
const RUNTIME_DIR: &str = keystone_config::engine_settings::RUNTIME_DIR_ENV;
/// SPEC §15.2: a run-time override of the engines' loopback port range, as
/// `start-end`, so two roles on one machine lease different engine ports
/// (owner rule 2026-09-25: one name for both roles; the standalone-only
/// `KEYSTONE_STANDALONE_ENGINE_PORTS` is a deprecated alias).
pub const ENGINE_PORTS_ENV: &str = keystone_config::engine_settings::ENGINE_PORTS_ENV;
pub use keystone_config::engine_settings::EngineOverrides;
/// SPEC §16.5 default engine port range.
const DEFAULT_ENGINE_PORTS: (u16, u16) = keystone_config::engine_settings::DEFAULT_ENGINE_PORTS;

/// SPEC §8.2 / T21 (owner decision 2026-09-25): the standalone rendezvous
/// root under the state directory, the same name a host uses.
const RENDEZVOUS_DIR: &str = "rendezvous";

/// ADR 0033 §4 (lifecycle design §1.8): the standalone root of each launch's
/// private LMCache directory, under the state directory.
const LMCACHE_DIR: &str = "lmcache";

/// ADR 0033 §§9, 10: why the standalone host's settings forbid LMCache, if
/// they do (`lmcache: off`, else `retention: zero`).
fn lmcache_forbidden(
    host: &keystone_config::effective::HostPolicy,
) -> Option<keystone_config::lmcache::LmcacheOffReason> {
    use keystone_config::lmcache::{HostLmcache, LmcacheOffReason, Retention};
    if host.lmcache == HostLmcache::Off {
        Some(LmcacheOffReason::HostOff)
    } else if host.retention == Retention::Zero {
        Some(LmcacheOffReason::RetentionZero)
    } else {
        None
    }
}

/// SPEC §8.2 / T21 (owner decision 2026-09-25): create the private rendezvous
/// root (0700, this user) or refuse one that is not, as a host does; no
/// permissions are changed. Then remove every directory in it that belongs to
/// no launch the store still retains: a stopped launch's directory whose
/// removal a crash interrupted, or one a previous run never recorded.
fn prepare_rendezvous_root(
    state_dir: &Path,
    retained: &std::collections::BTreeSet<String>,
) -> Result<PathBuf, StartError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let root = state_dir.join(RENDEZVOUS_DIR);
    match std::fs::DirBuilder::new().mode(0o700).create(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let private = std::fs::symlink_metadata(&root).is_ok_and(|meta| {
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o7777 == 0o700
    });
    if !private {
        return Err(StartError::Setting(format!(
            "the rendezvous directory `{RENDEZVOUS_DIR}` in the state directory must be a \
             directory owned by this user with mode 0700; no permissions were changed"
        )));
    }
    keystone_agent::rendezvous::RendezvousRoot::new(root.clone()).sweep(retained);
    Ok(root)
}

/// Create a private directory (0700, this user) or refuse one that is not.
fn prepare_private_dir(root: &Path) -> Result<(), StartError> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::DirBuilder::new().mode(0o700).create(root) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let private = std::fs::symlink_metadata(root).is_ok_and(|meta| {
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o7777 == 0o700
    });
    if private {
        Ok(())
    } else {
        Err(StartError::Setting(format!(
            "{} must be a directory owned by this user with mode 0700; no permissions were changed",
            root.display()
        )))
    }
}

/// A conservative KV grant for a unified-memory host: the ledger's deployment
/// budget bounds the engine's pool, and a smaller grant keeps two engines from
/// overcommitting the domain during a stop-start overlap.
const DEFAULT_KV_CACHE: &str = "16GiB";
/// How long `<engine> --version` is given before the probe is a refusal. A version
/// print that takes longer than this is not a healthy installation.
const FINGERPRINT_TIMEOUT: Duration = Duration::from_secs(20);

/// A booted standalone deployment graph: the controller operation engine
/// plus the durable store it runs against. Tests and the CLI drive
/// lifecycle through `controller`; the store is a separate connection to
/// the same WAL-backed file for direct observation. It is an `Rc`
/// (not `Arc`) because `Store` is not `Sync` and standalone observes it from one
/// thread; concurrent sharing comes with the F3 task architecture.
pub struct App {
    /// The lifecycle authority. One coordinator owns the durable state behind the
    /// controller lock, which is what makes a second authority impossible rather
    /// than merely discouraged.
    pub controller: Arc<CoordinatorLifecycle>,
    /// The coordinator's owned task. Dropping it requests shutdown, so the app holds
    /// it for as long as it serves.
    _coordinator: OwnedCoordinator,
    /// A separate read-only connection for direct observation in tests. It never
    /// writes: the coordinator is the only writer.
    pub store: Rc<keystone_controller::ownership::OwnedStoreConnection>,
    /// ADR 0018 §5: the embedded host's installations and the host document
    /// they publish. Deployments are qualified against that document, so it is
    /// kept rather than recomposed per request — recomposing risks declaring
    /// one thing at boot and a different thing at deploy. `engine add` and
    /// `remove` replace it through the control socket.
    host: Arc<crate::standalone_engines::EmbeddedHost>,
    /// Observed host capacity the published limits were derived from.
    capacity_bytes: i64,
    /// Design §1: the host's GPU shape, sampled once at boot. It decides the
    /// domains the host publishes and, on a discrete host, the deployment
    /// template and the memory observation.
    pub gpu_shape: HostShape,
    /// Servable router (F1: the standalone role's inference surface).
    router: axum::Router,
    /// ADR 0053: asynchronous video generation service shared across inference
    /// listener modes and playground.
    video_service: Arc<keystone_router::videos::VideoService>,
    management: axum::Router,
    /// ADR 0040 §12: one shutdown gate for inference and playground work.
    admission: Arc<crate::shutdown::Admission>,
    deps: keystone_router::RouterDeps,
    /// The embedded role's supervisors: readiness (SPEC §4.3, P3: re-proves
    /// the engines a restart adopted before any request is forwarded to
    /// them), engine exits (SPEC §13.2, W13), checkpoint digests (ADR 0014
    /// §7, WE3) and installer inspections (ADR 0044 §4). Joined by
    /// [`App::shutdown`]; aborted when the app is dropped.
    supervision: crate::shutdown::Supervision,
    /// Retained without side effects until both public listeners are bound.
    installer_recovery: Option<Arc<crate::standalone_engines::StandaloneAdmin>>,
    /// SPEC §10, ADR 0013 §8 (W10): the switcher, held so shutdown joins the
    /// `--evict` follow-ups it started.
    switcher: Arc<keystone_controller::switching::Switcher>,
    /// SPEC §15.2 (R13) / §15.3: values of the standalone document accepted but
    /// not honoured (only the `server.tls` block an older generator wrote),
    /// reported by the role at boot so nobody believes them in force.
    config_notices: Vec<String>,
    /// Design §9: the document's `server.listeners.inference.bind`, or the
    /// `0.0.0.0:8443` default when it states none.
    inference_bind: std::net::SocketAddr,
    /// Owner decision 2026-09-25: the document's
    /// `server.listeners.management.bind`, or `127.0.0.1:7443`.
    management_bind: std::net::SocketAddr,
    /// Design §9: the document's `server.listeners.inference.authentication`
    /// (`api_key` unless it states `none`).
    inference_auth: keystone_config::standalone::InferenceAuth,
    /// Design §9: the listener the role serves, reported to status.
    inference_listener: Arc<keystone_management::inference_listener::InferenceListenerView>,
}

impl App {
    /// SPEC §16.5: mount only on the separate loopback management listener.
    pub fn management_router(&self) -> axum::Router {
        self.management.clone()
    }

    /// Inject a resource sample before activating the standalone listeners.
    pub fn with_installation_observation(
        self,
        observation: keystone_agent::engine_install::ResourceObservation,
    ) -> Self {
        self.installer_recovery
            .as_ref()
            .expect("configure installation observations before binding listeners")
            .observation
            .set(observation)
            .expect("installation observations are configured once");
        self
    }

    /// Bind both listeners before activating installer inspection or admission.
    pub async fn bind_listeners(
        &mut self,
        inference: std::net::SocketAddr,
        management: std::net::SocketAddr,
    ) -> Result<(tokio::net::TcpListener, tokio::net::TcpListener), StartError> {
        let listener = tokio::net::TcpListener::bind(inference)
            .await
            .map_err(|error| listen_failed("inference", inference, error))?;
        let control = tokio::net::TcpListener::bind(management)
            .await
            .map_err(|error| listen_failed("management", management, error))?;
        if let Some(admin) = self.installer_recovery.take() {
            admin.resume_installations();
        }
        Ok((listener, control))
    }

    /// ADR 0040 §12: the listener closes the same gate the playground uses.
    pub fn admission(&self) -> Arc<crate::shutdown::Admission> {
        self.admission.clone()
    }

    /// SPEC §15.3: the standalone document's accepted-but-ignored values, one
    /// line each, for the role to report at boot.
    pub fn config_notices(&self) -> &[String] {
        &self.config_notices
    }

    pub fn router(&self) -> axum::Router {
        self.router.clone()
    }

    /// Design §9: the inference bind the standalone document states (default
    /// `0.0.0.0:8443`). The listener binds it unless `--listen` or
    /// `KEYSTONE_INFERENCE_ADDR` overrides it
    /// ([`effective_inference_address`]).
    pub fn inference_bind(&self) -> std::net::SocketAddr {
        self.inference_bind
    }

    /// Owner decision 2026-09-25: the management bind the standalone document
    /// states (default `127.0.0.1:7443`), unless `--management-listen` or
    /// `KEYSTONE_MANAGEMENT_ADDR` overrides it ([`management_override`]).
    pub fn management_bind(&self) -> std::net::SocketAddr {
        self.management_bind
    }

    /// Design §9: the inference authentication the standalone document
    /// states (`api_key` unless `none`). `--no-inference-auth` and
    /// `KEYSTONE_INFERENCE_AUTH` override it for one run
    /// ([`crate::exposure::effective_inference_auth`]).
    pub fn inference_auth(&self) -> keystone_config::standalone::InferenceAuth {
        self.inference_auth
    }

    /// Design §9: the router to serve on `bind` with `auth` for this run, and
    /// the listener recorded for status. With [`InferenceAuth::None`] the
    /// router's key check is off (`RouterDeps.inference_keys: None`); with
    /// [`InferenceAuth::ApiKey`] it is [`App::router`], which requires the
    /// key on every route (SPEC §13.3, T37).
    ///
    /// [`InferenceAuth::None`]: keystone_config::standalone::InferenceAuth::None
    /// [`InferenceAuth::ApiKey`]: keystone_config::standalone::InferenceAuth::ApiKey
    pub fn inference_router(
        &self,
        bind: std::net::SocketAddr,
        auth: keystone_config::standalone::InferenceAuth,
    ) -> axum::Router {
        use keystone_config::standalone::InferenceAuth;
        self.inference_listener
            .set(crate::exposure::listener_view(bind, auth));
        match auth {
            InferenceAuth::ApiKey => self.router.clone(),
            InferenceAuth::None => keystone_router::serve_router_with_videos(
                keystone_router::RouterDeps {
                    inference_keys: None,
                    ..self.deps.clone()
                },
                self.video_service.clone(),
            ),
        }
    }

    pub fn deps(&self) -> &keystone_router::RouterDeps {
        &self.deps
    }

    /// ADR 0008: the first registered installation's status view.
    pub fn installation_view(&self) -> serde_json::Value {
        self.host
            .installations()
            .views()
            .into_iter()
            .next()
            .unwrap_or(serde_json::Value::Null)
    }

    /// ADR 0018 §5: the runtime profiles the embedded host publishes now.
    pub fn profiles(&self) -> Vec<String> {
        self.host.profiles()
    }

    /// The embedded host document deployments are qualified against now.
    pub fn host_document(&self) -> serde_json::Value {
        self.host.document()
    }

    /// SPEC §4.3 (owner decision P3): an ordinary stop of the standalone role is a
    /// service restart. The coordinator's worker is joined so its durable work is
    /// recorded before the controller lock is released; no engine is stopped, and
    /// the next boot adopts and re-proves every Ready engine it left running.
    pub async fn shutdown(
        self,
    ) -> Result<
        keystone_controller::coordinator::WorkerStatus,
        keystone_controller::coordinator::CoordinatorError,
    > {
        let Self {
            supervision,
            switcher,
            _coordinator,
            deps,
            router,
            management,
            video_service,
            store,
            ..
        } = self;
        // ADR 0015 invariant 6: nothing the role started outlives it. The
        // supervisors finish the pass they are in and are joined, then the
        // switcher's follow-ups, then the coordinator's worker. Drop all
        // secondary SQLite handles before the coordinator closes so SQLite
        // checkpoints the WAL cleanly on graceful stop.
        drop(router);
        drop(management);
        drop(video_service);
        drop(store);
        supervision
            .join(crate::shutdown::SUPERVISION_JOIN_BOUND)
            .await;
        switcher
            .shutdown(crate::shutdown::SUPERVISION_JOIN_BOUND)
            .await;
        let worker = _coordinator.shutdown().await;
        // ADR 0037 §8: a stopping role flushes its spans for at most 2 seconds.
        deps.tracing.shutdown().await;
        worker
    }
}

/// The standalone listeners' addresses, each overridable for one run so two
/// roles can share a machine (SPEC §15.2: a run-time override of an ordinary
/// setting). Management stays on loopback (SPEC §16.5), so a management
/// address that is not loopback is refused. Inference follows the document's
/// rule (design §9): any unicast address with a non-zero port.
///
/// Design §9: one variable moves the inference listener of either role, the
/// server's and the standalone one's alike.
pub const INFERENCE_ADDR_ENV: &str = "KEYSTONE_INFERENCE_ADDR";
/// The standalone-only name [`INFERENCE_ADDR_ENV`] replaces. Still read, after
/// it, with a deprecation warning.
pub const DEPRECATED_INFERENCE_ADDR_ENV: &str = "KEYSTONE_STANDALONE_INFERENCE_ADDR";
/// Owner decision 2026-09-25: the standalone management address for one
/// run, for the role and its client commands alike (loopback only, unless
/// this run's `remote` is set, ADR 0040 §1).
pub const MANAGEMENT_ADDR_ENV: &str = "KEYSTONE_MANAGEMENT_ADDR";
/// The standalone-only name [`MANAGEMENT_ADDR_ENV`] replaces. Still read,
/// after it, with a deprecation warning.
pub const DEPRECATED_MANAGEMENT_ADDR_ENV: &str = "KEYSTONE_STANDALONE_MANAGEMENT_ADDR";
/// ADR 0040 §1: whether the management listener may bind off loopback for
/// one run, on the server and standalone roles alike (`--management-remote`
/// wins over it).
pub const MANAGEMENT_REMOTE_ENV: &str = "KEYSTONE_MANAGEMENT_REMOTE";

/// ADR 0040 §1: this run's `remote`, if a named form states it:
/// `--management-remote` (`flag`), then `KEYSTONE_MANAGEMENT_REMOTE` (`true`,
/// `false`, `1`, `0`, `on`, `off`; a malformed value is refused with its
/// name). `None` leaves it to the document.
pub fn management_remote_override(flag: bool) -> Result<Option<bool>, StartError> {
    if flag {
        return Ok(Some(true));
    }
    match std::env::var(MANAGEMENT_REMOTE_ENV) {
        Ok(text) if !text.is_empty() => {
            keystone_config::engine_settings::boolean(MANAGEMENT_REMOTE_ENV, &text)
                .map(Some)
                .map_err(|error| StartError::Setting(crate::settings::describe(&error)))
        }
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(StartError::Setting(format!(
            "{MANAGEMENT_REMOTE_ENV} must be true or false"
        ))),
    }
}

/// SPEC §16.5, owner decision 2026-09-25: the run-time override of the
/// management bind, if any: `--management-listen`, then
/// `KEYSTONE_MANAGEMENT_ADDR`, then the deprecated
/// `KEYSTONE_STANDALONE_MANAGEMENT_ADDR`. Each must be an address with a
/// non-zero port, on loopback unless this run's `remote` is set (ADR 0040
/// §1); a bad one is refused with its name.
pub fn management_override(
    flag: Option<std::net::SocketAddr>,
    remote: bool,
) -> Result<Option<std::net::SocketAddr>, StartError> {
    use keystone_config::standalone::management_address;
    let rule = if remote {
        "an address with a non-zero port that is not multicast, e.g. 0.0.0.0:7443"
    } else {
        "a loopback address with a port, e.g. 127.0.0.1:7443"
    };
    if let Some(address) = flag {
        return management_address(&address.to_string(), remote)
            .map(Some)
            .ok_or_else(|| {
                StartError::Setting(if remote {
                    format!("--management-listen {address} must be {rule}")
                } else {
                    format!(
                        "--management-listen {address} must be a loopback address with a \
                         non-zero port"
                    )
                })
            });
    }
    let (variable, value) = match std::env::var_os(MANAGEMENT_ADDR_ENV) {
        Some(value) => (MANAGEMENT_ADDR_ENV, value),
        None => match std::env::var_os(DEPRECATED_MANAGEMENT_ADDR_ENV) {
            Some(value) => (DEPRECATED_MANAGEMENT_ADDR_ENV, value),
            None => return Ok(None),
        },
    };
    value
        .into_string()
        .ok()
        .and_then(|text| management_address(&text, remote))
        .map(Some)
        .ok_or_else(|| StartError::Setting(format!("{variable} must be {rule}")))
}

/// ADR 0040 §1: the address a client on this box connects to for a
/// management listener bound at `bind`: an unspecified bind (`0.0.0.0`,
/// `::`) is reached through loopback on the same port; any other address as
/// it is.
pub fn connectable(bind: std::net::SocketAddr) -> std::net::SocketAddr {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    match bind.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => (Ipv4Addr::LOCALHOST, bind.port()).into(),
        IpAddr::V6(ip) if ip.is_unspecified() => (Ipv6Addr::LOCALHOST, bind.port()).into(),
        _ => bind,
    }
}

/// The management address a client command names with
/// `KEYSTONE_MANAGEMENT_ADDR` (or its deprecated alias), if any: on loopback
/// unless `KEYSTONE_MANAGEMENT_REMOTE` is set (ADR 0040 §1), and reached
/// through loopback when unspecified ([`connectable`]).
pub fn client_management_override() -> Result<Option<std::net::SocketAddr>, StartError> {
    let remote = management_remote_override(false)?.unwrap_or(false);
    Ok(management_override(None, remote)?.map(connectable))
}

/// SPEC §16.5, ADR 0040 §1: the management address a standalone role binds
/// this run when a named form moves it, checked before the boot so a bad
/// override refuses without side effects. The address is
/// `--management-listen` (`listen`), else `KEYSTONE_MANAGEMENT_ADDR` (or its
/// deprecated alias); `None` is the document's bind
/// ([`App::management_bind`]). It is on loopback unless this run's `remote`
/// is set: `--management-remote` (`remote_flag`), else
/// `KEYSTONE_MANAGEMENT_REMOTE`, else the document's `remote`.
///
/// The document at `path`, with `overrides` applied, is read for its
/// `remote` (a missing one is generated at the boot and states only the
/// overrides); a document the role refuses is left to the boot, which names
/// the refusal.
pub fn standalone_management_override(
    path: &Path,
    overrides: &SettingOverrides,
    listen: Option<std::net::SocketAddr>,
    remote_flag: bool,
) -> Result<Option<std::net::SocketAddr>, StartError> {
    let document = match std::fs::read_to_string(path) {
        Ok(text) => keystone_config::parse_document(&text)
            .and_then(|document| overrides.apply_and_validate(document))
            .ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut document = serde_json::json!({});
            overrides.apply(&mut document).ok().map(|()| document)
        }
        Err(_) => None,
    };
    let stated = document
        .and_then(|document| keystone_config::standalone::management_listener(&document).ok());
    let named = management_remote_override(remote_flag)?;
    let remote = named
        .or(stated.as_ref().map(|listener| listener.remote))
        .unwrap_or(false);
    let address = management_override(listen, remote)?;
    // ADR 0040 §1: `KEYSTONE_MANAGEMENT_REMOTE=false` takes an off-box
    // document bind back to the loopback rule.
    if let (None, Some(listener)) = (address, &stated) {
        if !remote && !listener.bind.ip().is_loopback() {
            return Err(StartError::Setting(format!(
                "{MANAGEMENT_REMOTE_ENV} is false, so the management listener binds a \
                 loopback address; server.listeners.management.bind is {}",
                listener.bind
            )));
        }
    }
    Ok(address)
}

/// Print a role warning that may carry the legacy `warning: ` prefix; the sink
/// adds its own.
pub fn role_warning(line: &str) {
    let text = line.strip_prefix("warning: ").unwrap_or(line);
    keystone_domain::role_log::notice(keystone_domain::role_log::Level::Warning, text);
}

/// The warning a role prints once at start when the deprecated
/// `KEYSTONE_STANDALONE_MANAGEMENT_ADDR` is set, or `None`.
pub fn deprecated_management_env_warning(flag: Option<std::net::SocketAddr>) -> Option<String> {
    std::env::var_os(DEPRECATED_MANAGEMENT_ADDR_ENV)?;
    let ignored = flag.is_some() || std::env::var_os(MANAGEMENT_ADDR_ENV).is_some();
    Some(format!(
        "warning: {DEPRECATED_MANAGEMENT_ADDR_ENV} is deprecated; use {MANAGEMENT_ADDR_ENV}{}",
        if ignored {
            " (ignored for this run: --management-listen or KEYSTONE_MANAGEMENT_ADDR is set)"
        } else {
            ""
        }
    ))
}

/// Design §9: the run-time override of the inference bind, if any, for the
/// server and standalone roles alike. Precedence: `--listen`, then
/// `KEYSTONE_INFERENCE_ADDR`, then the deprecated `KEYSTONE_STANDALONE_INFERENCE_ADDR`
/// ([`deprecated_inference_env_warning`]). Each must be a unicast address with a
/// non-zero port ([`keystone_config::standalone::inference_address`]). Checked
/// before the role boots, so a bad value refuses without side effects.
pub fn inference_override(
    listen: Option<std::net::SocketAddr>,
) -> Result<Option<std::net::SocketAddr>, StartError> {
    use keystone_config::standalone::inference_address;
    if let Some(address) = listen {
        return inference_address(&address.to_string())
            .map(Some)
            .ok_or_else(|| {
                StartError::Setting(format!(
                    "--listen {address} must have a non-zero port and not be multicast"
                ))
            });
    }
    let (variable, value) = match std::env::var_os(INFERENCE_ADDR_ENV) {
        Some(value) => (INFERENCE_ADDR_ENV, value),
        None => match std::env::var_os(DEPRECATED_INFERENCE_ADDR_ENV) {
            Some(value) => (DEPRECATED_INFERENCE_ADDR_ENV, value),
            None => return Ok(None),
        },
    };
    value
        .into_string()
        .ok()
        .and_then(|text| inference_address(&text))
        .map(Some)
        .ok_or_else(|| {
            StartError::Setting(format!(
                "{variable} must be an address with a non-zero port that is not \
                 multicast, e.g. 0.0.0.0:8443 or 127.0.0.1:8443"
            ))
        })
}

/// The warning a role prints once at start when the deprecated
/// `KEYSTONE_STANDALONE_INFERENCE_ADDR` is set, or `None`.
pub fn deprecated_inference_env_warning(listen: Option<std::net::SocketAddr>) -> Option<String> {
    std::env::var_os(DEPRECATED_INFERENCE_ADDR_ENV)?;
    let ignored = listen.is_some() || std::env::var_os(INFERENCE_ADDR_ENV).is_some();
    Some(format!(
        "warning: {DEPRECATED_INFERENCE_ADDR_ENV} is deprecated; use {INFERENCE_ADDR_ENV}{}",
        if ignored {
            " (ignored for this run: --listen or KEYSTONE_INFERENCE_ADDR is set)"
        } else {
            ""
        }
    ))
}

/// Design §9, owner rule (flag > environment > document > default): the
/// address the inference listener of either role binds for this run.
/// `--listen` > `KEYSTONE_INFERENCE_ADDR` (or its deprecated alias) > the
/// document's inference `bind` (`document_bind`, which is `0.0.0.0:8443` when
/// the document states none).
pub fn effective_inference_address(
    document_bind: std::net::SocketAddr,
    listen: Option<std::net::SocketAddr>,
) -> Result<std::net::SocketAddr, StartError> {
    Ok(inference_override(listen)?.unwrap_or(document_bind))
}

/// Final review I8: where a role records the management address it serves
/// on this run, under its own owner-only state directory, so client commands
/// find a role started with `--management-listen`.
pub fn recorded_management_path(state_dir: &Path) -> PathBuf {
    state_dir.join("run").join("management-address")
}

/// Record the management address a role serves on (`<state>/run`, 0700; the
/// file 0600, replaced atomically). A failure is reported, never fatal: a
/// client still finds the role by `KEYSTONE_MANAGEMENT_ADDR` or its document.
pub fn record_management_address(state_dir: &Path, address: std::net::SocketAddr) {
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
    let path = recorded_management_path(state_dir);
    let written = (|| -> std::io::Result<()> {
        let dir = path.parent().expect("a parent");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let temporary = dir.join(".management-address.tmp");
        let _ = std::fs::remove_file(&temporary);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        writeln!(file, "{address}")?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)
    })();
    if let Err(error) = written {
        keystone_domain::role_log::notice(
            keystone_domain::role_log::Level::Warning,
            &format!(
                "could not record the management address in {} ({error}); clients \
                 find it through KEYSTONE_MANAGEMENT_ADDR or the role document",
                path.display()
            ),
        );
    }
}

/// The management address a role under `state_dir` recorded, as a client on
/// this box reaches it. ADR 0040 §1: the role records only the address it
/// was allowed to bind, so an off-box one is accepted, and an unspecified
/// bind is reached through loopback ([`connectable`]).
pub fn recorded_management_address(state_dir: &Path) -> Option<std::net::SocketAddr> {
    let text = std::fs::read_to_string(recorded_management_path(state_dir)).ok()?;
    keystone_config::standalone::parse_management_address(text.trim()).map(connectable)
}

/// Owner decision 2026-09-25: the management address a client command uses
/// for the standalone role under `state_dir`: `KEYSTONE_MANAGEMENT_ADDR` (or its
/// deprecated alias), else `server.listeners.management.bind` of the
/// standalone document under the state root with this environment's
/// `KEYSTONE_SET__…` overrides, else `127.0.0.1:7443`. Between the variable and
/// the document: the address the role recorded when it started
/// ([`recorded_management_address`]), so a role started with
/// `--management-listen` is found without the variable.
pub fn standalone_management_address(state_dir: &Path) -> Result<std::net::SocketAddr, StartError> {
    if let Some(address) = client_management_override()? {
        return Ok(address);
    }
    // Final review I8: the address the role serves on this run, which a
    // `--management-listen` start recorded.
    if let Some(address) = recorded_management_address(state_dir) {
        return Ok(address);
    }
    let document = state_dir.join("config").join("standalone.yaml");
    let text = match std::fs::read_to_string(&document) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(keystone_config::standalone::DEFAULT_MANAGEMENT_BIND
                .parse()
                .expect("valid default"))
        }
        Err(error) => return Err(error.into()),
    };
    let refused = |error: keystone_config::ConfigError| {
        StartError::Setting(format!(
            "{}: {}",
            document.display(),
            crate::settings::describe(&error)
        ))
    };
    let overrides = keystone_config::setting_overrides::SettingOverrides::from_process(
        ConfigKind::Standalone,
        &[],
    )
    .map_err(refused)?;
    let parsed = keystone_config::parse_document(&text)
        .and_then(|parsed| overrides.apply_and_validate(parsed))
        .map_err(refused)?;
    keystone_config::standalone::management_bind(&parsed)
        .map(connectable)
        .map_err(refused)
}

impl App {
    /// Create a deployment that can actually be started.
    ///
    /// A deployment comes into existence together with the effective configuration
    /// it will be qualified against, because the coordinator starts only what it can
    /// qualify. Creating a bare record first — which is what the previous path did —
    /// produces a deployment that can be named and never run.
    pub fn deploy(&self, name: &str, source: ModelSource) -> Result<String, StartError> {
        self.deploy_with_deadline(
            name,
            source,
            crate::standalone_config::DEFAULT_REQUEST_DEADLINE,
        )
    }

    /// Deploy while naming the request deadline the deployment carries.
    ///
    /// The deadline bounds how far ahead an operation on this deployment may be
    /// scheduled, so it is the deployment's property rather than the caller's, and
    /// stating it is how the live suite observes what the bound actually does.
    /// [`App::deploy`] passes the default.
    pub fn deploy_with_deadline(
        &self,
        name: &str,
        source: ModelSource,
        request_deadline: &str,
    ) -> Result<String, StartError> {
        let host = self.host.document();
        // The first profile: the environment's when a variable names one.
        let first = self
            .host
            .named()
            .into_iter()
            .next()
            .ok_or_else(|| {
                StartError::Deploy(
                    "this role has no engine: register one with `keystone engine add <path>`, then deploy"
                        .into(),
                )
            })?;
        // Design §3: a discrete host sizes the deployment from the checkpoint's
        // weights; a unified host from its observed capacity, as before.
        let memory = match &self.gpu_shape {
            HostShape::Discrete(gpus) => {
                let weights = checkpoint_weights(&first.installation.models_root, &source)?;
                crate::standalone_config::discrete_template_memory(
                    gpus,
                    &host,
                    weights,
                    declared_kv_cache(&first.installation)?,
                )
                .ok_or_else(|| StartError::Deploy("the host publishes no GPU".into()))?
            }
            HostShape::Unified | HostShape::NoGpu => {
                crate::standalone_config::TemplateMemory::Unified {
                    capacity_bytes: self.capacity_bytes,
                }
            }
        };
        // Spec §3, §11: a request the device cannot hold is refused here,
        // before anything is stored.
        let mut deployment = crate::standalone_config::deployment_document(
            name,
            name,
            &source,
            &memory,
            request_deadline,
            first.installation.deep_park,
            &first.profile,
        )
        .map_err(StartError::Template)?;
        // ADR 0014 §2: the engine configuration the environment asked for. On a
        // discrete host its memory block is the template's: the device request
        // is sized from the checkpoint, not from a unified KV default.
        let template = deployment["engine_config"]["memory"].take();
        deployment["engine_config"] = first.installation.engine_config.clone();
        if matches!(
            memory,
            crate::standalone_config::TemplateMemory::Device { .. }
        ) {
            deployment["engine_config"]["memory"] = template;
        }
        let receipt = self
            .controller
            .create_configuration(
                "standalone",
                name,
                &serde_json::json!({ "config": deployment }).to_string(),
                &host,
            )
            .map_err(|error| StartError::Deploy(error.to_string()))?;
        Ok(receipt.deployment_id)
    }
}

/// A standalone listener that cannot bind names itself and its address; the
/// error keeps its kind, so the exit code is unchanged.
pub fn listen_failed(
    listener: &str,
    address: std::net::SocketAddr,
    failure: std::io::Error,
) -> StartError {
    let hint = match failure.kind() {
        std::io::ErrorKind::AddrInUse => {
            " (another keystone role or program listens there; stop it or choose another address)"
        }
        _ => "",
    };
    StartError::Io(std::io::Error::new(
        failure.kind(),
        format!("cannot listen on {address} for the {listener} listener: {failure}{hint}"),
    ))
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("config: {0}")]
    Config(#[from] keystone_config::error::ConfigError),
    #[error("store: {0}")]
    Store(#[from] keystone_store::StoreError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("credentials missing: refusing to serve without a generated api key")]
    MissingCredentials,
    /// The message names what was expected, because a bare refusal leaves an
    /// operator guessing.
    #[error("no engine installation: {0}")]
    NoEngineInstallation(String),
    /// ADR 0018 §5: an environment-variable profile and a registered one
    /// share a name.
    #[error("{0}")]
    ProfileExists(String),
    #[error("controller ownership: {0}")]
    Ownership(keystone_controller::OwnedStateError),
    /// Issue #407 / SPEC §13.2: another role already holds the exclusive
    /// controller lock on this state directory (`controller_owned`).
    #[error(
        "state directory is already owned by another running role ({0}); \
         use the existing role or choose a different state directory"
    )]
    StateAlreadyOwned(std::io::Error),
    #[error("coordinator: {0}")]
    Coordinator(#[from] keystone_controller::coordinator::CoordinatorError),
    #[error("deploy: {0}")]
    Deploy(String),
    /// SPEC §15.3: a run-time setting that is present but malformed is refused.
    #[error("invalid setting: {0}")]
    Setting(String),
    /// Design §1: integrated and discrete GPUs on one host are refused at
    /// boot, not guessed at (`unsupported_gpu_topology`).
    #[error("{0}")]
    GpuTopology(keystone_agent::gpu_memory::GpuShapeError),
    /// Issue 384: the state requires a GPU and the reading of the machine's
    /// GPUs did not show one (`device_unobserved`).
    #[error("{0}")]
    GpuUnobserved(String),
    /// Spec §3, §11: the generated deployment cannot fit this host's device
    /// (`insufficient_device_memory`).
    #[error("{0}")]
    Template(crate::standalone_config::TemplateError),
    /// SPEC §15.2 (existing identity mismatched: fail for recovery): the
    /// state belongs to the standalone host named `stored`, and this
    /// machine's hostname is now `current` (`host_name_changed`).
    #[error(
        "this state directory belongs to the standalone host `{stored}`, but this machine's \
         hostname is now `{current}`, and Keystone names its host after the hostname. A \
         container gets a new hostname each time it is created: run it with \
         `docker run --hostname {stored}`, or on a machine set the hostname back to `{stored}`"
    )]
    HostNameChanged { stored: String, current: String },
}

/// Discrete GPU design §6: each discrete GPU's total memory by driver index,
/// from the boot sample. Empty on a unified host or one without a GPU.
fn device_totals(shape: &HostShape) -> std::collections::BTreeMap<u32, i64> {
    match shape {
        HostShape::Discrete(gpus) => gpus
            .iter()
            .filter_map(|gpu| Some((gpu.index, gpu.memory.as_ref()?.total_bytes)))
            .collect(),
        HostShape::Unified | HostShape::NoGpu => Default::default(),
    }
}

/// ADR 0014 §5: the sum of a local checkpoint's weight-file sizes, sized with
/// the same bounded, confined walk the digest uses (a stat per file, no hash).
/// A relative path resolves against the model store (spec §7).
///
/// Design §3: a discrete deployment's device request is sized from these
/// weights, so a local checkpoint that cannot be sized here (a path outside the
/// store, a missing directory) is refused rather than given a guessed request.
/// A Hugging Face or HTTP source is not on disk yet: `None`, and the request is
/// sized once the download is measured (review decision, ADR 0014 §7).
fn checkpoint_weights(models_root: &Path, source: &ModelSource) -> Result<Option<i64>, StartError> {
    let ModelSource::Local { path } = source else {
        return Ok(None);
    };
    let checkpoint = models_root.join(path);
    keystone_agent::checkpoint::CheckpointVerifier::in_memory()
        .size(models_root, &checkpoint)
        .map(|size| Some(size.weights_bytes))
        .map_err(|error| {
            StartError::Deploy(format!(
                "the checkpoint at {} could not be sized ({error:?}); a discrete GPU \
                 deployment is sized from its weights",
                checkpoint.display()
            ))
        })
}

/// Review decision (discrete GPU design §3): the KV cache the operator stated
/// with `KEYSTONE_KV_CACHE_BYTES`, which a discrete template honours within the
/// card or refuses. `None` when the installation carries the unified default.
fn declared_kv_cache(installation: &EngineInstallation) -> Result<Option<i64>, StartError> {
    if !installation.kv_cache_declared {
        return Ok(None);
    }
    let stated = installation.engine_config["memory"]["kv_cache"]
        .as_str()
        .ok_or_else(|| StartError::Setting(format!("{KV_CACHE_BYTES} is not a byte size")))?;
    keystone_config::effective::parse_bytes(stated)
        .ok()
        .filter(|bytes| *bytes > 0)
        .map(Some)
        .ok_or_else(|| {
            StartError::Setting(format!("{KV_CACHE_BYTES} is not a byte size: {stated}"))
        })
}

pub(crate) fn startup_ownership_error(
    error: keystone_controller::OwnedStateError,
    preparing_new_state: bool,
) -> StartError {
    match error {
        keystone_controller::OwnedStateError::Ownership(error)
            if preparing_new_state && error.kind() != std::io::ErrorKind::WouldBlock =>
        {
            StartError::Config(keystone_config::ConfigError::new(
                keystone_config::ConfigErrorCode::Io,
                "config",
                format!("failed to prepare state: {error}"),
            ))
        }
        error => StartError::from(error),
    }
}

impl From<keystone_controller::OwnedStateError> for StartError {
    fn from(error: keystone_controller::OwnedStateError) -> Self {
        match error {
            keystone_controller::OwnedStateError::Store(error) => Self::Store(error),
            keystone_controller::OwnedStateError::Ownership(error)
                if error.kind() == std::io::ErrorKind::WouldBlock =>
            {
                Self::StateAlreadyOwned(error)
            }
            error => Self::Ownership(error),
        }
    }
}

impl From<ProviderError> for StartError {
    fn from(error: ProviderError) -> Self {
        match error {
            ProviderError::NoEngineInstallation(what) => StartError::NoEngineInstallation(what),
            error @ ProviderError::ProfileExists(_) => StartError::ProfileExists(error.to_string()),
        }
    }
}

impl From<StartError> for StructuredError {
    fn from(err: StartError) -> Self {
        let code =
            match err {
                // SPEC §13.2 / T33: newer or ambiguous prerelease schemas
                // need operator recovery; restarting this binary never heals them.
                StartError::Store(
                    keystone_store::StoreError::FromNewerVersion { .. }
                    | keystone_store::StoreError::IncompatiblePrereleaseSchema { .. },
                )
                | StartError::Ownership(keystone_controller::OwnedStateError::Store(
                    keystone_store::StoreError::FromNewerVersion { .. }
                    | keystone_store::StoreError::IncompatiblePrereleaseSchema { .. },
                )) => crate::output::STORE_FROM_NEWER_VERSION,
                StartError::Config(_) => "invalid_config",
                // Found live 2026-10-03: a state path that breaks the ownership
                // rules is the operator's to change, not an internal fault.
                StartError::Ownership(keystone_controller::OwnedStateError::Ownership(
                    ref error,
                )) if error.kind() == std::io::ErrorKind::PermissionDenied => "invalid_config",
                StartError::StateAlreadyOwned(_) => crate::output::CONTROLLER_OWNED,
                StartError::NoEngineInstallation(_) => "invalid_config",
                StartError::ProfileExists(_) => "profile_exists",
                StartError::Setting(_) => "invalid_config",
                StartError::GpuTopology(error) => error.code(),
                StartError::GpuUnobserved(_) => "device_unobserved",
                StartError::Template(ref error) => error.code(),
                StartError::HostNameChanged { .. } => crate::output::HOST_NAME_CHANGED,
                _ => "internal",
            };
        StructuredError {
            code,
            message: err.to_string(),
            retry_after_ms: None,
        }
    }
}

/// The engine installation this host declares through its environment.
///
/// Spec §7: everything the published host table needs is stated here, so what a
/// deployment is qualified against is what the operator configured. Nothing is
/// invented: without an executable and a model store there is no installation, and
/// standalone refuses to boot rather than come up unable to run anything.
pub struct EnvEngineProvider {
    /// The managed runtime directory (`<state root>/runtime`) used when
    /// no layer names a runtime directory. `None` means there is none, and a
    /// run must name its runtime directory.
    managed_runtime: Option<PathBuf>,
    /// Owner rule 2026-09-25: this run's engine flags, the top layer.
    flags: EngineOverrides,
    /// The standalone document's `host:` block settings, the YAML layer
    /// ([`EngineProvider::configure`]).
    document: std::sync::Mutex<EngineOverrides>,
    /// ADR 0023 §2: where a TensorFold's build toolchain is looked for.
    toolchain: keystone_config::toolchain::ToolchainSearch,
}

impl EnvEngineProvider {
    pub fn new() -> Self {
        Self {
            managed_runtime: None,
            flags: EngineOverrides::default(),
            document: Default::default(),
            toolchain: Default::default(),
        }
    }

    /// Looks for a TensorFold's build toolchain in `search` (a test's own
    /// directories) instead of the system's.
    pub fn with_toolchain_search(
        mut self,
        search: keystone_config::toolchain::ToolchainSearch,
    ) -> Self {
        self.toolchain = search;
        self
    }

    /// SPEC §3.3 / ADR 0001: without `KEYSTONE_RUNTIME_DIR`, the engine runs
    /// from the binary's embedded runtime, written to `dir`.
    pub fn with_managed_runtime(dir: PathBuf) -> Self {
        Self {
            managed_runtime: Some(dir),
            ..Self::new()
        }
    }

    /// Owner rule 2026-09-25: this run's engine flags, which win over the
    /// environment and the document.
    pub fn with_flags(mut self, flags: EngineOverrides) -> Self {
        self.flags = flags;
        self
    }

    /// The engine settings in force: flag > environment > document > default
    /// (`keystone_config::engine_settings`).
    fn settings(&self) -> Result<keystone_config::engine_settings::EngineSettings, ProviderError> {
        let env = EngineOverrides::from_process_env()
            .map_err(|error| no_installation(format!("{}: {}", error.path, error.detail)))?;
        let document = self
            .document
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        Ok(keystone_config::engine_settings::resolve(
            &self.flags,
            &env,
            &document,
        ))
    }
}

impl Default for EnvEngineProvider {
    fn default() -> Self {
        Self::new()
    }
}

/// A variable's value, or `None` when it is unset or empty. An empty value is not a
/// setting: it is the shape a mistyped export leaves behind.
fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn no_installation(what: impl Into<String>) -> ProviderError {
    ProviderError::NoEngineInstallation(what.into())
}

impl EnvEngineProvider {
    /// The role's installation of `engine` at `executable`: models root,
    /// ports, KV default, runtime directory and switches from the environment.
    fn role_installation(
        &self,
        engine: Engine,
        executable: PathBuf,
    ) -> Result<EngineInstallation, ProviderError> {
        self.role_installation_as(engine, executable, None, None)
    }

    /// As [`Self::role_installation`], with the version given instead of
    /// probed and the deep-park switch given instead of read. ADR 0018 §5: a
    /// registered profile's version was checked by `engine add`, so nothing is
    /// executed for it at start, and its own deep-park switch decides which
    /// runtime modules it needs.
    fn role_installation_as(
        &self,
        engine: Engine,
        executable: PathBuf,
        fingerprint: Option<&str>,
        deep_park: Option<bool>,
    ) -> Result<EngineInstallation, ProviderError> {
        // Owner rule 2026-09-25: every setting below is resolved flag >
        // environment > `host:` block > default (`engine_settings`); a
        // malformed value in any layer is refused, even when a registered
        // profile states its own.
        let settings = self.settings()?;
        let role = self.role_settings()?;
        // SPEC §9.1 / T21 / ADR 0012: deep parking is on unless the host opts
        // out. Sleep mode follows the same switch as deep parking.
        let mut deep_park = deep_park.unwrap_or(settings.deep_park);
        // ADR 0039 §2: the line follows the file name.
        let line = keystone_config::registration::executable_line(engine, &executable);
        // ADR 0023 §2, §6: an environment TensorFold install is checked
        // for its build toolchain as `engine add` checks it, and never parks.
        // ADR 0039 §2: the toolchain check runs for the Python line only.
        if engine == Engine::Tensorfold {
            deep_park = false;
            if fingerprint.is_none() && line.is_python() {
                let bin = executable.parent().unwrap_or(Path::new(""));
                keystone_config::toolchain::check(
                    bin,
                    role.cuda_home.as_deref(),
                    &self.toolchain.system,
                )
                .map_err(|missing| {
                    no_installation(format!("toolchain_missing: {}", missing.for_local_engine()))
                })?;
            }
        }
        // ADR 0029 §2: llama.cpp never parks, and an environment install is
        // refused while the machine-wide config.ini exists, as `engine add`
        // refuses it, before anything is run.
        if engine == Engine::Llamacpp {
            deep_park = false;
            if fingerprint.is_none() {
                if let Some(refusal) =
                    keystone_config::llamacpp::system_config_refusal(&self.toolchain.system_root)
                {
                    return Err(no_installation(format!("engine_unsupported: {refusal}")));
                }
            }
        }
        let trust_remote_code = settings.trust_remote_code;
        let installation_drift = settings.installation_drift;
        let build_fingerprint = match (fingerprint, settings.build_fingerprint) {
            (Some(registered), _) => registered.to_owned(),
            (None, Some(declared)) => declared,
            (None, None) => probe_fingerprint(&executable, engine)?,
        };
        let declared_kv = settings.kv_cache;
        let kv_cache_declared = declared_kv.is_some();
        let kv_cache_bytes = declared_kv.unwrap_or_else(|| DEFAULT_KV_CACHE.to_string());
        // ADR 0014 §1: the installation keeps host-fixed arguments only; engine
        // tuning belongs to the deployment. SGLang's protected entry takes no
        // argument vector (`engine_policy.rs` refuses any on that family).
        // ADR 0014 §5 (owner decision 2026-09-25): no `--max-model-len`
        // default; an undeclared context is fitted to the KV grant at launch.
        // Explicit engine args are kept as the host's fixed args.
        let args = match engine {
            Engine::Vllm | Engine::Tensorfold | Engine::Llamacpp => settings.args,
            // ADR 0031 §1: a role's own installation is never a custom engine.
            Engine::Sglang | Engine::Custom => Vec::new(),
        };
        // ADR 0014 §2, §5: the generated standalone deployment states its KV
        // cache; its memory request is the Ready allocation it declares.
        let engine_config = serde_json::json!({"memory": {"kv_cache": kv_cache_bytes}});
        verify_runtime(&role.runtime_dir, engine, line, deep_park)?;
        Ok(EngineInstallation {
            engine,
            executable,
            build_fingerprint,
            engine_config,
            kv_cache_declared,
            deep_park,
            trust_remote_code,
            models_root: role.models_root,
            runtime_dir: role.runtime_dir,
            args,
            installation_drift,
            // ADR 0039 §2: no CUDA toolkit is recorded for the native line.
            cuda_home: role.cuda_home.filter(|_| line.is_python()),
            engine_ports: role.engine_ports,
            registered: None,
        })
    }
}

impl EngineProvider for EnvEngineProvider {
    /// The environment's one installation. ADR 0018 §5: with both variables
    /// set this is the vLLM one; [`Self::installations`] publishes both.
    fn installation(&self) -> Result<EngineInstallation, ProviderError> {
        let settings = self.settings()?;
        let installations = settings.installations();
        match installations.into_iter().next() {
            Some((_, engine, executable)) => self.role_installation(engine, executable),
            None => Err(no_installation(format!(
                "this host declares no engine: set {ENGINE_BIN} (or {SGLANG_BIN} \
                 for SGLang, {TENSORFOLD_BIN} for TensorFold, {LLAMACPP_BIN} for \
                 llama.cpp, or host.local_engine) to the engine's executable"
            ))),
        }
    }

    fn role_settings(&self) -> Result<RoleSettings, ProviderError> {
        let settings = self.settings()?;
        // Owner decision 2026-09-25: the models directory is optional here.
        // Unset, the installation names none (an empty path) and the role
        // resolves `model_store.path` or `~/models` with the shared rule
        // (`keystone_config::model_settings`); set, it must be a directory.
        let models_root = match env_value(MODELS_ROOT) {
            None => PathBuf::new(),
            Some(value) => {
                let root = keystone_config::model_settings::absolute(MODELS_ROOT, &value)
                    .map_err(|error| no_installation(error.detail))?;
                if !root.is_dir() {
                    return Err(no_installation(format!(
                        "{MODELS_ROOT} is not a directory: {}",
                        root.display()
                    )));
                }
                root
            }
        };
        let groups = settings.groups();
        Ok(RoleSettings {
            runtime_dir: runtime_dir(settings.runtime_dir, self.managed_runtime.as_deref())?,
            engine_ports: settings.engine_ports.unwrap_or(DEFAULT_ENGINE_PORTS),
            models_root,
            // SPEC §13.3 amendment (owner decision 2026-09-25): the role's own
            // installation names its CUDA toolkit explicitly (`--cuda-home`,
            // `KEYSTONE_CUDA_HOME` or `local_engine.cuda_home`); nothing is detected.
            cuda_home: settings.cuda_home,
            groups,
        })
    }

    fn configure(&self, host: &serde_json::Value) -> Result<(), ProviderError> {
        let stated = EngineOverrides::from_document(host)
            .map_err(|error| no_installation(format!("host.{}: {}", error.path, error.detail)))?;
        *self
            .document
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = stated;
        Ok(())
    }

    fn installations(
        &self,
        registered: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Vec<NamedInstallation>, ProviderError> {
        // ADR 0018 §5: one variable is `local`, as always; both (refused
        // before, so nothing depends on it) are `local-vllm` and `local-sglang`.
        let named = |profile: &str, installation| NamedInstallation {
            profile: profile.into(),
            installation,
        };
        // Owner rule 2026-09-25: the same names a host gives its
        // `local_engine` profiles (`engine_settings::EngineSettings::installations`).
        let mut all = Vec::new();
        let installations = self.settings()?.installations();
        for (profile, engine, executable) in installations {
            all.push(named(profile, self.role_installation(engine, executable)?));
        }
        for (name, profile) in registered {
            if all.iter().any(|n| &n.profile == name) {
                return Err(ProviderError::ProfileExists(name.clone()));
            }
            let engine = profile["engine"]
                .as_str()
                .and_then(Engine::from_name)
                .unwrap_or(Engine::Vllm);
            let executable = PathBuf::from(profile["executable"].as_str().unwrap_or_default());
            let base = self.role_installation_as(
                engine,
                executable,
                Some(profile["build_fingerprint"].as_str().unwrap_or("unknown")),
                Some(profile["security"]["deep_park"].as_str() != Some("disabled")),
            )?;
            all.push(named(
                name,
                keystone_controller::engine_provider::from_profile(&base, profile),
            ));
        }
        Ok(all)
    }

    fn bindings_for_host(
        &self,
        _clock: ServiceClock,
        log_dir: PathBuf,
        runtime_dir: PathBuf,
        device_totals: std::collections::BTreeMap<u32, i64>,
        memory: crate::host_observation::MemoryReader,
        placement_inventory: Option<keystone_config::effective::HostPolicy>,
    ) -> Arc<dyn EngineBindings> {
        // ADR 0014 §7, Q9: the checkpoint stat cache is private host state,
        // kept beside the logs in the standalone state directory.
        let cache = log_dir.with_file_name("checkpoints");
        // SPEC §8.2 / T21 (owner decision 2026-09-25): SGLang launches keep
        // their file rendezvous in the private root the role created at start
        // (`<state>/rendezvous`, as on a host), never the entry's /tmp fallback.
        let bindings = ProfileBindings::new(log_dir.clone(), runtime_dir)
            .with_device_totals(device_totals)
            .with_memory_reader(memory)
            .with_placement_inventory(placement_inventory)
            .with_checkpoint_cache(cache)
            .with_rendezvous_root(log_dir.with_file_name(RENDEZVOUS_DIR))
            // ADR 0033 §4 (lifecycle design §1.8): each launch's private
            // LMCache directory, in the root the role created at start.
            .with_lmcache_root(log_dir.with_file_name(LMCACHE_DIR))
            .with_engine_cache_root(log_dir.with_file_name("engines"));
        // SPEC §9.2 (W5): memory-saver SGLang launches enroll their saver
        // observation in a private directory beside the logs. One that cannot
        // be made private leaves the source unset, and Park is refused.
        let observation = log_dir.with_file_name("observation");
        let private = {
            use std::os::unix::fs::{DirBuilderExt, MetadataExt};
            let _ = std::fs::DirBuilder::new().mode(0o700).create(&observation);
            std::fs::symlink_metadata(&observation).is_ok_and(|meta| {
                meta.is_dir()
                    && meta.uid() == unsafe { libc::geteuid() }
                    && meta.mode() & 0o7777 == 0o700
            })
        };
        Arc::new(if private {
            bindings.with_saver_observation(observation)
        } else {
            bindings
        })
    }

    fn tools_factory(&self) -> ToolsFactory {
        // Spec §3: the builder owns the processes it launches, and the association
        // it is given is what records their identities before they can run.
        // ADR 0033 §10: under the launch's spawn policy.
        Arc::new(|association, policy| {
            Arc::new(DurableProcessLaunch::new(association).with_policy(policy))
        })
    }
}

/// Where keystone's own guard middleware lives.
///
/// Spec §3: the guard is imported by the engine over `PYTHONPATH`, so a directory
/// that does not contain it is not a runtime directory. SPEC §3.3 / ADR 0001
/// (owner decision 2026-09-24): by default it is the managed copy of the
/// runtime embedded in this binary, `<state root>/runtime`, written or
/// refreshed here; `KEYSTONE_RUNTIME_DIR` names another (development), which is
/// never written to.
fn runtime_dir(
    declared: Option<PathBuf>,
    managed: Option<&Path>,
) -> Result<PathBuf, ProviderError> {
    let dir = match (declared, managed) {
        (Some(declared), _) => declared,
        (None, Some(managed)) => {
            crate::managed_runtime::prepare(managed)
                .map_err(|error| no_installation(format!("managed runtime directory: {error}")))?;
            managed.to_path_buf()
        }
        (None, None) => {
            return Err(no_installation(format!(
                "no runtime directory: set {RUNTIME_DIR} to keystone's runtime directory"
            )))
        }
    };
    if !dir.join("keystone_vllm_guard.py").is_file() {
        return Err(no_installation(format!(
            "{} holds no keystone_vllm_guard.py, so the engine's control routes could \
             not be guarded; set {RUNTIME_DIR} to keystone's runtime directory",
            dir.display()
        )));
    }
    // ADR 0014 §6 / owner decision Q11: every vLLM launch runs through keystone's
    // protected entry in the same directory; refused here, where the
    // installation is resolved, rather than as an engine that exits at spawn.
    if !dir.join(keystone_adapters::vllm::VLLM_ENTRY).is_file() {
        return Err(no_installation(format!(
            "{} holds no {}, so vLLM's reserved settings could not be enforced; \
             set {RUNTIME_DIR} to keystone's runtime directory",
            dir.display(),
            keystone_adapters::vllm::VLLM_ENTRY
        )));
    }
    // The protected wrapper's validator refuses a path whose canonical form
    // differs from itself, so a runtime directory named through `..` is
    // canonicalized here, where the installation is resolved — a launch would
    // otherwise fail at render with a refusal this boot could have prevented
    // (found live: the default CARGO_MANIFEST_DIR-relative directory carries
    // `..` and every SGLang launch was refused before spawning).
    dir.canonicalize()
        .map_err(|error| no_installation(format!("runtime directory {}: {error}", dir.display())))
}

/// The runtime modules one installation of `engine` imports from `dir`.
/// `deep_park` is the host's switch: with it on, a parking vLLM deployment
/// renders sleep mode, whose entry imports the capability probes (ADR 0008).
/// ADR 0039 §2: a native TensorFold installation (`line`) imports none.
fn verify_runtime(
    dir: &Path,
    engine: Engine,
    line: keystone_config::tensorfold_native::TensorfoldLine,
    deep_park: bool,
) -> Result<(), ProviderError> {
    // SPEC §9.1, §13.3 / T21 T37: the same integrity the host agent requires
    // before a launch. The engine imports keystone's modules from this directory,
    // so one another account could rewrite is refused here, before anything
    // is served.
    keystone_agent::runtime_integrity::verify(
        dir,
        keystone_agent::runtime_integrity::required_files(engine, line, deep_park),
    )
    .map_err(|error| {
        no_installation(format!(
            "runtime_integrity: {error}; keystone's runtime modules must be regular files \
             owned by this user, never writable by other, and writable by group \
             only through this user's private group"
        ))
    })
}

/// [`probe_fingerprint`] for the host role, which states `local_engine`
/// profiles in its document (owner rule 2026-09-25).
pub(crate) fn engine_version(engine: Engine, executable: &Path) -> Result<String, String> {
    probe_fingerprint(executable, engine).map_err(|error| error.to_string())
}

/// What the installed engine says it is.
///
/// The fingerprint pins the recipe, so it has to come from the installation rather
/// than from a constant that would keep claiming the same build after an upgrade.
/// A probe that fails or hangs is a refusal: an engine that cannot print its own
/// version is not one this host should publish.
fn probe_fingerprint(executable: &Path, engine: Engine) -> Result<String, ProviderError> {
    // ADR 0039 §2: the native TensorFold binary's version is read by the
    // bounded standard-output check `engine add` runs (cleared environment,
    // own process group), and must agree with the release's `VERSION`.
    if keystone_config::registration::executable_line(engine, executable).is_native() {
        return native_fingerprint(executable);
    }
    // ADR 0029 §2: `llama-server --version` writes to standard error.
    let reads_stderr = engine == Engine::Llamacpp;
    let (stdout, stderr) = if reads_stderr {
        (Stdio::null(), Stdio::piped())
    } else {
        (Stdio::piped(), Stdio::null())
    };
    let mut child = Command::new(executable)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .map_err(|error| {
            no_installation(format!(
                "{} could not be run to read its version ({error}); set \
                 {ENGINE_FINGERPRINT} if this host publishes one another way",
                executable.display()
            ))
        })?;
    let deadline = Instant::now() + FINGERPRINT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(no_installation(format!(
                    "{} did not print its version within {} seconds",
                    executable.display(),
                    FINGERPRINT_TIMEOUT.as_secs()
                )));
            }
            Err(error) => {
                return Err(no_installation(format!(
                    "the version probe for {} could not be waited on: {error}",
                    executable.display()
                )))
            }
        }
    };
    let mut printed = String::new();
    // The child has exited, so this reads what it left in the pipe and returns.
    if let Some(mut stderr) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut stderr, &mut printed);
    }
    if let Some(mut stdout) = child.stdout.take() {
        let _ = std::io::Read::read_to_string(&mut stdout, &mut printed);
    }
    // ADR 0023 §2: `tensorfold 0.6.0` publishes `0.6.0`, as `engine add`
    // records it. ADR 0029 §2: llama.cpp publishes `<v>+<commit>`, as
    // `engine add` records it. vLLM and SGLang publish what they print.
    let fingerprint = match engine {
        Engine::Tensorfold => printed
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .and_then(|line| line.split_whitespace().last())
            .unwrap_or_default()
            .to_owned(),
        Engine::Llamacpp => {
            keystone_config::llamacpp::LlamacppBuild::parse_version_output(&printed)
                .map(|build| build.fingerprint())
                .unwrap_or_default()
        }
        Engine::Vllm | Engine::Sglang => printed.trim().to_owned(),
        // ADR 0031 §1: a role's own installation is never a custom engine.
        Engine::Custom => String::new(),
    };
    if !status.success() || fingerprint.is_empty() {
        return Err(no_installation(format!(
            "{} printed no version, so there is nothing to pin this recipe to; set \
             {ENGINE_FINGERPRINT} to publish one explicitly",
            executable.display()
        )));
    }
    Ok(fingerprint)
}

/// ADR 0039 §2: the checked version of a native TensorFold binary, the
/// profile's `build_fingerprint`; a binary that is not a release's
/// `bin/tensorfold-native`, or whose version line cannot be read, is refused.
fn native_fingerprint(executable: &Path) -> Result<String, ProviderError> {
    let refused = |detail: String| {
        no_installation(format!(
            "{}: {detail}; set {ENGINE_FINGERPRINT} if this host publishes one another way",
            executable.display()
        ))
    };
    let resolved = keystone_agent::engines::resolve(executable)
        .map_err(|error| refused(format!("{}: {error}", error.code())))?;
    keystone_agent::engines::check_version(
        &resolved,
        keystone_agent::engines::VERSION_CHECK_TIMEOUT,
    )
    .map(|reported| reported.build_fingerprint)
    .map_err(|error| refused(format!("{}: {error}", error.code())))
}

/// Boot the embedded standalone graph (SPEC §15.2 no-config matrix) against the
/// engine installation this host's environment declares.
pub async fn start_standalone(state_dir: &Path) -> Result<App, StartError> {
    start_standalone_from(state_dir, None).await
}

/// As [`start_standalone`], with the role document named by `--config` when
/// `config` is given.
///
/// SPEC §15.2 (R13): an explicit document is the one that is honoured. A
/// missing or invalid explicit document refuses the boot; it is never replaced
/// by the generated default, and nothing is written under
/// `<state_dir>/config`. The state root is still `state_dir`, so a document
/// that names another `state_dir` is refused (SPEC §15.3).
pub async fn start_standalone_from(
    state_dir: &Path,
    config: Option<&Path>,
) -> Result<App, StartError> {
    start_standalone_with_models(state_dir, config, &ModelOverrides::default()).await
}

/// As [`start_standalone_from`], with this run's `--models-root`,
/// `--model-sources` and `--model-sources-max` (owner decision 2026-09-25:
/// flag > environment > document > default).
pub async fn start_standalone_with_models(
    state_dir: &Path,
    config: Option<&Path>,
    flags: &ModelOverrides,
) -> Result<App, StartError> {
    start_standalone_with_settings(state_dir, config, flags, &EngineOverrides::default()).await
}

/// As [`start_standalone_with_models`], with this run's engine flags too
/// (owner rule 2026-09-25: `--vllm-bin`, `--engine-ports` and the rest win
/// over their variables and the `host:` block of the document).
pub async fn start_standalone_with_settings(
    state_dir: &Path,
    config: Option<&Path>,
    flags: &ModelOverrides,
    engines: &EngineOverrides,
) -> Result<App, StartError> {
    start_standalone_with_overrides(
        state_dir,
        config,
        flags,
        engines,
        &SettingOverrides::none(ConfigKind::Standalone),
    )
    .await
}

/// As [`start_standalone_with_settings`], with this run's generic overrides
/// (owner decision 2026-09-25: `--set` > `KEYSTONE_SET__…` > the document),
/// applied to the standalone document before it is validated.
pub async fn start_standalone_with_overrides(
    state_dir: &Path,
    config: Option<&Path>,
    flags: &ModelOverrides,
    engines: &EngineOverrides,
    overrides: &SettingOverrides,
) -> Result<App, StartError> {
    start_standalone_production(
        state_dir,
        config,
        flags,
        engines,
        overrides,
        ConfigHome::Process,
    )
    .await
}

/// Final review I14: the production boot with its registered engines read
/// from `<config_home>/keystone/engines.yaml` instead of this process's config
/// home, for a test of the production path that must not read the
/// developer's registrations.
pub async fn start_standalone_with_config_home(
    state_dir: &Path,
    config_home: &Path,
) -> Result<App, StartError> {
    start_standalone_production(
        state_dir,
        None,
        &ModelOverrides::default(),
        &EngineOverrides::default(),
        &no_overrides(),
        ConfigHome::Isolated(config_home.to_path_buf()),
    )
    .await
}

async fn start_standalone_production(
    state_dir: &Path,
    config: Option<&Path>,
    flags: &ModelOverrides,
    engines: &EngineOverrides,
    overrides: &SettingOverrides,
    config_home: ConfigHome,
) -> Result<App, StartError> {
    start_standalone_in(
        state_dir,
        config,
        Arc::new(
            EnvEngineProvider::with_managed_runtime(state_dir.join("runtime"))
                .with_flags(engines.clone()),
        ),
        crate::host_observation::proc_meminfo(),
        // Design §1: the production boot reads the GPUs with the bounded
        // `nvidia-smi` collector, retrying a present but failing one for
        // [`keystone_agent::gpu_memory::BOOT_RETRY_WINDOW`] (issue 384). A
        // machine without one reads nothing and publishes the unified shape,
        // exactly as before.
        GpuSource {
            boot: BootGpu {
                observe: Arc::new(keystone_agent::gpu_memory::observe_for_boot),
                retry: keystone_agent::gpu_memory::boot_retry(),
                clock: Arc::new(keystone_agent::gpu_memory::SystemClock::new()),
            },
            runtime: Arc::new(keystone_agent::gpu_memory::sample),
        },
        crate::device_inventory::collect,
        flags,
        overrides,
        config_home,
    )
    .await
}

/// Boot against an explicit provider, which is how a test supplies an installation
/// it controls instead of one the environment happens to name.
///
/// The test entry points observe no GPU and collect no device inventory, so
/// the published policy is the one a test states rather than the one the
/// machine running it happens to have; [`start_standalone_with_gpu`] states a
/// sample.
pub async fn start_standalone_with(
    state_dir: &Path,
    provider: Arc<dyn EngineProvider>,
) -> Result<App, StartError> {
    start_standalone_inner(
        state_dir,
        None,
        provider,
        crate::host_observation::proc_meminfo(),
        no_gpu(),
        &ModelOverrides::default(),
        &no_overrides(),
    )
    .await
}

/// As [`start_standalone_with`], reading host memory through `memory`. SPEC
/// §7: standalone derives its limits from observed capacity; a test states that
/// capacity explicitly so it passes the same on a machine with little memory
/// free as on one with plenty.
pub async fn start_standalone_with_memory(
    state_dir: &Path,
    provider: Arc<dyn EngineProvider>,
    memory: crate::host_observation::MemoryReader,
) -> Result<App, StartError> {
    start_standalone_inner(
        state_dir,
        None,
        provider,
        memory,
        no_gpu(),
        &ModelOverrides::default(),
        &no_overrides(),
    )
    .await
}

/// As [`start_standalone_with_memory`], sampling the host's GPUs through `gpu`
/// instead of `nvidia-smi` (design §1).
pub async fn start_standalone_with_gpu(
    state_dir: &Path,
    provider: Arc<dyn EngineProvider>,
    memory: crate::host_observation::MemoryReader,
    gpu: Arc<GpuSampler>,
) -> Result<App, StartError> {
    start_standalone_inner(
        state_dir,
        None,
        provider,
        memory,
        GpuSource::sampled(gpu),
        &ModelOverrides::default(),
        &no_overrides(),
    )
    .await
}

/// As [`start_standalone_with_gpu`], reading the boot's GPUs through `observe`
/// (which tells a missing `nvidia-smi` from a failing one, and is asked again
/// within `retry` on `clock`, where the state requires a card) and every later
/// reading through `gpu`. A seam for tests of the boot decision (issue 384).
pub async fn start_standalone_with_gpu_observer(
    state_dir: &Path,
    provider: Arc<dyn EngineProvider>,
    memory: crate::host_observation::MemoryReader,
    observe: Arc<GpuObserver>,
    retry: BootRetry,
    clock: Arc<dyn BootClock>,
    gpu: Arc<GpuSampler>,
) -> Result<App, StartError> {
    start_standalone_inner(
        state_dir,
        None,
        provider,
        memory,
        GpuSource {
            boot: BootGpu {
                observe,
                retry,
                clock,
            },
            runtime: gpu,
        },
        &ModelOverrides::default(),
        &no_overrides(),
    )
    .await
}

/// The source of a boot that observes no GPU.
fn no_gpu() -> GpuSource {
    GpuSource::sampled(Arc::new(|| None))
}

/// SPEC §3: how a boot collects the host's NVIDIA device inventory, from its
/// runtime directory and its one GPU sample. Production runs the bounded
/// Python collector ([`crate::device_inventory::collect`]).
type InventoryCollector = fn(&Path, Option<&GpuSample>) -> Option<InventoryPublication>;

/// The collector of a boot with an explicit provider (a test's): it reads no
/// device of the machine running it, as such a boot samples no GPU
/// ([`no_gpu`]). The real collector reads `/proc` and `/sys`, and on a machine
/// with an NVIDIA device it publishes that machine's hostname as the host's
/// name (found on host A: the test boots published their policy and their
/// memory warnings under the hostname instead of `standalone`).
fn no_inventory(_: &Path, _: Option<&GpuSample>) -> Option<InventoryPublication> {
    None
}

/// As [`start_standalone_with_memory`], with an explicit role document
/// (`--config`); see [`start_standalone_from`].
pub async fn start_standalone_configured(
    state_dir: &Path,
    config: Option<&Path>,
    provider: Arc<dyn EngineProvider>,
    memory: crate::host_observation::MemoryReader,
) -> Result<App, StartError> {
    start_standalone_inner(
        state_dir,
        config,
        provider,
        memory,
        no_gpu(),
        &ModelOverrides::default(),
        &no_overrides(),
    )
    .await
}

/// As [`start_standalone_configured`], sampling the GPUs through `gpu`, with
/// this run's model flags ([`start_standalone_with_models`]).
pub async fn start_standalone_configured_with_models(
    state_dir: &Path,
    config: Option<&Path>,
    provider: Arc<dyn EngineProvider>,
    memory: crate::host_observation::MemoryReader,
    gpu: Arc<GpuSampler>,
    flags: &ModelOverrides,
) -> Result<App, StartError> {
    start_standalone_inner(
        state_dir,
        config,
        provider,
        memory,
        GpuSource::sampled(gpu),
        flags,
        &no_overrides(),
    )
    .await
}

/// As [`start_standalone_configured`], with generic overrides (owner decision
/// 2026-09-25: `--set` > `KEYSTONE_SET__…` > the document).
pub async fn start_standalone_configured_with_overrides(
    state_dir: &Path,
    config: Option<&Path>,
    provider: Arc<dyn EngineProvider>,
    memory: crate::host_observation::MemoryReader,
    overrides: &SettingOverrides,
) -> Result<App, StartError> {
    start_standalone_inner(
        state_dir,
        config,
        provider,
        memory,
        no_gpu(),
        &ModelOverrides::default(),
        overrides,
    )
    .await
}

/// Design §9: the owner-only file of a standalone state root that holds the
/// API key and the admin token (`identity/credentials`).
pub fn credentials_path(state_dir: &Path) -> PathBuf {
    state_dir.join("identity").join("credentials")
}

/// No generic override.
fn no_overrides() -> SettingOverrides {
    SettingOverrides::none(ConfigKind::Standalone)
}

/// Owner decision 2026-09-25: the embedded host's models directory and
/// model-source policy, resolved by the shared rule
/// (`keystone_config::model_settings`): flag > environment > `host:` block of the
/// standalone document > default. An installation that names a models
/// directory (`KEYSTONE_MODELS_ROOT`, or a test provider's own) is the
/// environment's layer; the default is `~/models`, created when missing. A
/// named directory must already exist.
fn standalone_models(
    stated_host: &serde_json::Value,
    role: &RoleSettings,
    flags: &ModelOverrides,
) -> Result<keystone_config::model_settings::ModelSettings, StartError> {
    use keystone_config::model_settings::{default_models_root, resolve, RootSource};
    let mut env = ModelOverrides::from_process_env()
        .map_err(|error| StartError::Setting(format!("{}: {}", error.path, error.detail)))?;
    env.models_root = Some(role.models_root.clone()).filter(|root| !root.as_os_str().is_empty());
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let settings = resolve(
        stated_host,
        flags,
        &env,
        default_models_root(home.as_deref()).as_deref(),
    )
    .map_err(|error| StartError::Setting(format!("{}: {}", error.path, error.detail)))?;
    if settings.root_source == RootSource::Default {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&settings.models_root)?;
    } else if !settings.models_root.is_dir() {
        return Err(StartError::Setting(format!(
            "the models directory is not a directory: {}",
            settings.models_root.display()
        )));
    }
    Ok(settings)
}

/// Where a standalone boot looks for `<config home>/keystone/engines.yaml` when
/// no role document is named.
#[derive(Debug, Clone)]
enum ConfigHome {
    /// `XDG_CONFIG_HOME`, else `~/.config`, of this process (production).
    Process,
    /// Final review I14: a boot with an explicit provider (a test's) reads its
    /// own, never the developer's, registered engines.
    Isolated(PathBuf),
}

async fn start_standalone_inner(
    state_dir: &Path,
    config: Option<&Path>,
    provider: Arc<dyn EngineProvider>,
    memory: crate::host_observation::MemoryReader,
    gpu: GpuSource,
    flags: &ModelOverrides,
    overrides: &SettingOverrides,
) -> Result<App, StartError> {
    start_standalone_in(
        state_dir,
        config,
        provider,
        memory,
        gpu,
        no_inventory,
        flags,
        overrides,
        ConfigHome::Isolated(state_dir.join(".config")),
    )
    .await
}

/// The standalone role's durable state, under `state_dir/server`.
///
/// SPEC §10 (owner decision 2026-10-18): standalone is one machine, so an OS
/// crash or power loss that loses the last request-lease commits also ends
/// the engine work they account for; its request ledger commits with
/// `synchronous=NORMAL` ([`keystone_store::RequestLedgerSync::LocalEnginesOnly`]).
fn standalone_owned_state(
    preparing: keystone_controller::ownership::LockedCoordinatorStore,
    secrets: SecretsKey,
) -> Result<OwnedCoordinatorState, keystone_controller::OwnedStateError> {
    Ok(preparing.begin_session(secrets)?.with_local_engines_only())
}

/// SPEC §15.2 (existing identity mismatched: fail for recovery): a standalone
/// host is published under the machine's hostname (the device inventory's
/// `host_id`), and its state belongs to that name. `hostname` is that name for
/// this start; when the state names another host, the start is refused
/// `host_name_changed` with both names and the fix. Fresh state (no embedded
/// host recorded yet) and an unchanged name proceed.
///
/// Only the embedded host this role owns is compared: enrolled hosts a store
/// also holds are never read. A start without a device inventory publishes the
/// fixed name `standalone`, not the hostname, so it is not compared here.
pub fn check_host_name(store: &Store, hostname: Option<&str>) -> Result<(), StartError> {
    let Some(current) = hostname else {
        return Ok(());
    };
    let stored = store
        .embedded_host_name()
        .map_err(|error| StartError::Deploy(format!("stored host name unreadable: {error}")))?;
    match stored {
        Some(stored) if stored != current => Err(StartError::HostNameChanged {
            stored,
            current: current.to_owned(),
        }),
        _ => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_standalone_in(
    state_dir: &Path,
    config: Option<&Path>,
    provider: Arc<dyn EngineProvider>,
    memory: crate::host_observation::MemoryReader,
    gpu: GpuSource,
    inventory: InventoryCollector,
    flags: &ModelOverrides,
    overrides: &SettingOverrides,
    config_home: ConfigHome,
) -> Result<App, StartError> {
    // Fail-closed credentials (SPEC §15.2, design §9): the generated api key
    // lives in the protected credentials file. There is no constant fallback:
    // credentials that cannot be read, even ones created by this boot, refuse
    // to serve (MissingCredentials) instead of serving with a guessable key.
    //
    // SPEC §15.2 (R13): an explicit `--config` that is missing or invalid is an
    // error here; it is never replaced by a generated default.
    let keystone_config::defaults::StartupDocument {
        path,
        text,
        needs_generation,
    } = keystone_config::defaults::read_startup_document(
        ConfigKind::Standalone,
        config,
        state_dir,
    )?;
    // SPEC §10 (W10): the switch drain bound, `server.switching.drain_timeout`
    // of the standalone document; 30 s when it names none.
    let (
        switch_drain_timeout,
        idle,
        timing_header,
        config_notices,
        inference_bind,
        management_listener,
        inference_auth,
        stated_host,
        group_stall_timeout,
        (server_tracing, host_tracing),
    ) = {
        // SPEC §§15.2–15.3: resolve and validate without generating defaults.
        let absolute = |p: &Path| std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf());
        let config_dir = absolute(path.parent().unwrap_or(Path::new(".")));
        let load = || -> Result<_, StartError> {
            let invalid =
                |error: keystone_config::ConfigError| StartError::Config(overrides.annotate(error));
            // Owner decision 2026-09-25: the generic overrides are applied to
            // the document before it is validated, exactly as if it stated
            // them.
            let raw = keystone_config::parse_document(&text).map_err(invalid)?;
            let document = overrides.apply_and_validate(raw).map_err(invalid)?;
            // SPEC §15.3: a value this role would silently ignore (another state
            // directory or listener, TLS, a model store, profiles, numeric limits)
            // is refused before any side effect.
            // SPEC §15.2 (R13): the `server.tls` block an older generator wrote is
            // accepted and reported; every other value is refused.
            let ignored = keystone_config::standalone::check_honoured(
                &document,
                &config_dir,
                &absolute(state_dir),
            )
            .map_err(invalid)?;
            Ok((document, ignored))
        };
        let (document, ignored) = load()?;
        let server_invalid = |mut error: keystone_config::ConfigError| {
            if !error.path.starts_with("KEYSTONE_") {
                error.path.insert_str(0, "server.");
            }
            StartError::Config(overrides.annotate(error))
        };
        (
            keystone_config::remote_roles::switch_drain_timeout(&document["server"])
                .map_err(server_invalid)?,
            // SPEC §6.5 (W5): `server.lifecycle_defaults`, off unless named.
            keystone_config::remote_roles::idle_timeouts(&document["server"])
                .map_err(server_invalid)?,
            // SPEC §17 (M80): `server.observability.timing_header`, off unless set.
            keystone_config::remote_roles::timing_header(&document["server"])
                .map_err(server_invalid)?,
            ignored.iter().map(ToString::to_string).collect::<Vec<_>>(),
            // Design §9: validated by `check_honoured` above. An explicit bind
            // is always honoured (owner decision 2026-09-29).
            keystone_config::standalone::inference_bind(&document)?,
            // Owner decision 2026-09-25, ADR 0040 §1: validated by
            // `check_honoured` above.
            keystone_config::standalone::management_listener(&document)?,
            // Design §9: `server.listeners.inference.authentication`
            // (`api_key` unless the document states `none`). The flag and
            // KEYSTONE_INFERENCE_AUTH are applied by the caller for this run.
            keystone_config::standalone::inference_auth(&document, false)?,
            // Owner decision 2026-09-25: `host.model_store` and
            // `host.model_sources`, validated by `check_honoured` above.
            document["host"].clone(),
            // ADR 0028 §11 (decided 2026-10-06), owner rule (standalone is a
            // server and one host): `server.groups.stall_timeout` and
            // KEYSTONE_GROUP_STALL_TIMEOUT are honoured as on a server (a
            // malformed or zero value refuses the start); standalone never
            // runs a group, so no request of it is watched.
            keystone_config::remote_roles::server_groups(&document["server"])
                .and_then(|groups| groups.with_overrides(None, &|name| std::env::var(name).ok()))
                .map_err(server_invalid)?
                .stall_timeout,
            // ADR 0037 §12, T03: `server.observability.tracing` covers the
            // whole process; `host.observability.tracing` takes only
            // `engines`, exporting to the server block's loopback endpoint.
            keystone_config::tracing::standalone_tracing(&document)?,
        )
    };
    // Owner decision 2026-10-20: `host.engine_logs` (validated by
    // `check_honoured` above) holds for every launch from here on;
    // `--debug-engine-logs` is refused with `memory` before any side effect.
    let engine_logs = keystone_config::remote_roles::engine_logs(&stated_host)?;
    keystone_launchers::engine_log_relay::keep_in_memory(
        engine_logs == keystone_config::remote_roles::EngineLogs::Memory,
    )
    .map_err(|error| StartError::Setting(error.to_string()))?;
    // Owner decision 2026-10-22: `host.engine_telemetry` (validated by
    // `check_honoured` above) holds for every launch from here on.
    keystone_adapters::engine_telemetry::set_host_setting(
        keystone_config::remote_roles::engine_telemetry(&stated_host)?,
    );
    // ADR 0037 §7: `host.observability.tracing.engines` holds for every
    // launch from here on.
    keystone_adapters::engine_tracing::set_host_setting(
        keystone_adapters::engine_tracing::HostEngineTracing {
            engines_on: host_tracing.engines == keystone_config::EngineTracingSetting::On,
            endpoint: host_tracing.export.as_ref().map(|e| e.endpoint.clone()),
        },
    );
    // ADR 0037 §§1, 8: one tracing for the whole process (router and its
    // embedded host), off unless the server block names an endpoint.
    let tracing = crate::role_tracing::start(
        server_tracing.export.as_ref(),
        server_tracing.sample_ratio,
        server_tracing.caller_context,
        keystone_trace::Service::Standalone,
    )
    .map_err(StartError::Setting)?;
    if tracing.is_on() {
        keystone_agent::host_tracing::install(tracing.clone());
    }
    let server_dir = state_dir.join("server");
    let db_path = server_dir.join("srv.sqlite3");
    let needs_credentials = config.is_some()
        && !db_path.try_exists()?
        && !state_dir
            .join("identity")
            .join("credentials")
            .try_exists()?;
    // SPEC §15.2 / T02: only the first-run generation paths repaired the
    // outer root in 0.2.0; an existing ordinary root keeps its permissions.
    let repairable_root = if needs_generation || needs_credentials {
        state_dir
    } else {
        server_dir.as_path()
    };
    // SPEC §13.2 / T04: every pure configuration refusal above precedes
    // ownership; every generation, repair and store open below retains it.
    let ownership = keystone_controller::ownership::CoordinatorStateLock::bootstrap_with_root(
        &server_dir,
        repairable_root,
    )
    .map_err(|error| startup_ownership_error(error, needs_generation || needs_credentials))?;
    // Issue 384: the machine's GPUs are read, and what they mean for this state
    // is decided, under the lock and before anything else is written: a start
    // that is refused for a GPU reading that never came leaves the state tree
    // as the lock bootstrap left it (the state directories and their
    // permissions, `controller.lock`), with no generated document, credentials,
    // store migration or runtime refresh.
    let requirement = keystone_store::resource_policy::stored_device_requirement_at(&db_path)
        .map_err(StartError::Store)?;
    let GpuSource { boot, runtime: gpu } = gpu;
    let window = boot.retry.window;
    let observation = {
        let boot = Arc::new(boot);
        tokio::task::spawn_blocking(move || crate::boot_gpu::read(&boot, requirement))
            .await
            .map_err(|_| StartError::Deploy("the GPU reading did not finish".into()))?
    };
    let judged = crate::boot_gpu::judge(&observation, requirement, window)?;
    if needs_generation {
        resolve_startup(ConfigKind::Standalone, config, state_dir)?;
    }
    // SPEC §15.2: an explicit document is operator configuration, not state,
    // so it does not bring the credentials a generated default would. A state
    // root that has never served (no store, no credentials) gets them now, once,
    // exactly as a first implicit start would. A root that has served and lost
    // its credentials is not repaired: it refuses below (MissingCredentials).
    if needs_credentials {
        keystone_config::defaults::create_standalone_credentials(state_dir)?;
    }
    let preparing = ownership.open()?;
    // A stored policy that could not be read before the store was recovered is
    // read now; one that still cannot be understood counts as requiring a card.
    let crate::boot_gpu::BootShape {
        shape: gpu_shape,
        sample: gpu_sample,
        warning: gpu_warning,
    } = match judged {
        crate::boot_gpu::Judgement::Settled(settled) => settled,
        crate::boot_gpu::Judgement::Pending => {
            let opened = match preparing.store().stored_device_requirement() {
                StoredDeviceRequirement::Unknown => StoredDeviceRequirement::Device,
                known => known,
            };
            match crate::boot_gpu::judge(&observation, opened, window)? {
                crate::boot_gpu::Judgement::Settled(settled) => settled,
                crate::boot_gpu::Judgement::Pending => {
                    unreachable!("a known requirement is never pending")
                }
            }
        }
    };
    let credentials = read_management_credentials(state_dir)?;

    // SPEC §8 (amended 2026-10-01): what this host publishes about its engines
    // is what it has. There is no fallback installation: a host with none
    // starts and publishes none. ADR 0018 §5: the environment's
    // installations and the profiles registered in the state directory's
    // engines.yaml (ADR 0018 amendment A4); duplicate names are refused.
    // The standalone document is never written.
    let engines = Some(crate::engine::role_engines(
        state_dir,
        config,
        &|key| match &config_home {
            ConfigHome::Process => std::env::var(key).ok().filter(|value| !value.is_empty()),
            ConfigHome::Isolated(home) => {
                (key == "XDG_CONFIG_HOME").then(|| home.to_string_lossy().into_owned())
            }
        },
    )?);
    // ADR 0018 amendment A3: a profile for an engine kind this release does
    // not know (a newer release wrote it) is skipped with a warning.
    let (registered, held_out_profiles) = match &engines {
        Some(path) => {
            let file = keystone_config::registration::EnginesFile::load_with_custom(path)?;
            let held_out_profiles = crate::standalone_engines::held_out_profiles(&file);
            let (runnable, skipped) = file.runnable();
            for unknown in skipped {
                role_warning(&unknown.warning(path));
            }
            (runnable, held_out_profiles)
        }
        None => (serde_json::Map::new(), serde_json::Map::new()),
    };
    for (name, profile) in &registered {
        keystone_config::registration::check_profile(name, profile)?;
    }
    // Owner rule 2026-09-25: the `host:` block's engine settings are the
    // YAML layer of the installation (flag > environment > YAML > default).
    provider.configure(&stated_host)?;
    // Role-level settings (runtime directory, ports, model store) are the same
    // for every installation, and a role with none still has them.
    let role = provider.role_settings()?;
    let mut named = provider.installations(&registered)?;
    // Owner decision 2026-09-25 (standalone is a server plus one host): the
    // models directory and the model-source policy, by the rule a host uses.
    let models = standalone_models(&stated_host, &role, flags)?;
    for n in &mut named {
        n.installation.models_root = models.models_root.clone();
    }
    let environment_fingerprint = match named.first() {
        Some(first) => format!("standalone-{}", first.installation.build_fingerprint),
        None => "standalone-none".to_owned(),
    };
    let capacity_bytes = memory()
        .map(|sample| sample.memory.capacity_bytes)
        .map_err(|error| StartError::Deploy(format!("host capacity unreadable: {error}")))?;

    // Design §1: the shape the one boot reading describes decides the domains
    // this host publishes, as judged above (`boot_gpu`).
    // SPEC §3: the NVIDIA device inventory is a host fact published at boot
    // like the fingerprints. The collector is bounded and closed-error: a
    // machine with no NVIDIA devices, or one whose collection fails or
    // overruns its bound, publishes nothing, and an SGLang deployment then
    // fails placement honestly at the native gate instead of the host
    // claiming placement it cannot corroborate.
    let inventory = inventory(&role.runtime_dir, gpu_sample.as_ref());

    // The host's own accounting units, resolved before anything can observe or be
    // admitted against them. The coordinator's observation source is named by these,
    // so it has to exist before the coordinator does.
    let declared_host = {
        let mut host = crate::standalone_config::host_policy(
            &named,
            &environment_fingerprint,
            capacity_bytes,
            inventory.as_ref(),
            &gpu_shape,
            role.engine_ports,
        );
        models.write_into(&mut host);
        crate::standalone_config::apply_stated_queue(&mut host, &stated_host);
        // ADR 0033 §9, §10: the stated `lmcache` and `retention`, published.
        keystone_config::standalone::publish_host_settings(&mut host, &stated_host);
        // ADR 0028 §3: the host's group policy, by the shared writer.
        role.groups.write_into(&mut host)?;
        crate::standalone_config::apply_stated_memory(&mut host, &stated_host, capacity_bytes)
            .map_err(StartError::Setting)?;
        // The host's own policy, normalized exactly as resolution normalizes
        // it (`resolve_effective(..).host` is this same value). Nothing here
        // sizes a deployment: a card too small for any template boots and
        // refuses each deployment with `insufficient_device_memory` and its
        // numbers, instead of the whole start failing on a sized probe.
        normalize_standalone_host_policy(&host)?
    };

    // SPEC §15.2: check the existing host identity before key creation or
    // session advancement, using the already-owned preparation connection.
    check_host_name(
        preparing.store(),
        inventory
            .as_ref()
            .map(|published| published.host_id.as_str()),
    )?;

    // Spec §3: the identity key that seals every per-launch engine key lives in a
    // file beside the database, not in it, and it has to outlive the process or a
    // restart could not authenticate against an engine it left running.
    let secrets = SecretsKey::load_or_create(&state_dir.join("identity").join("secrets.key"))?;
    let owner = Arc::new(std::sync::Mutex::new(standalone_owned_state(
        preparing, secrets,
    )?));
    let store = Rc::new(keystone_controller::ownership::OwnedStoreConnection::open(
        owner.clone(),
    )?);
    // SPEC §8.2 / T21 (owner decision 2026-09-25): the private rendezvous root,
    // swept of directories no retained launch owns before any launch runs.
    {
        let retained = owner
            .lock()
            .map_err(|_| StartError::Deploy("ownership mutex poisoned".into()))?
            .store()
            .retained_incarnations()
            .map_err(|error| StartError::Deploy(format!("retained launches: {error}")))?;
        prepare_rendezvous_root(state_dir, &retained)?;
        // ADR 0033 §4 (lifecycle design §1.8): the private LMCache root,
        // swept the same way of directories no retained launch owns.
        let lmcache = state_dir.join(LMCACHE_DIR);
        prepare_private_dir(&lmcache)?;
        keystone_agent::rendezvous::RendezvousRoot::new(lmcache).sweep(&retained);
    }
    // ADR 0033 §§9, 10 (finding 9, live 2026-10-22): the `lmcache` and
    // `retention` this start runs under, recorded before anything is placed
    // or started, so LMCache is planned from them and not from the settings
    // a revision was resolved under: a role restarted into `lmcache: off` or
    // `retention: zero` relaunches, and later starts, without a server.
    owner
        .lock()
        .map_err(|_| StartError::Deploy("ownership mutex poisoned".into()))?
        .store()
        .record_embedded_host_settings(
            &declared_host.name,
            declared_host.lmcache,
            declared_host.retention,
            keystone_protocol::now_unix_ms(),
        )
        .map_err(|error| StartError::Deploy(format!("host LMCache settings: {error}")))?;
    // ADR 0023 §3: the private TensorFold build cache root.
    prepare_private_dir(&state_dir.join("engines"))?;
    let options = CoordinatorOptions {
        // Spec §4: a cold start reads weights off disk, which this project measured
        // taking a minute on a small model; the protocol bound would give up on a
        // healthy engine mid-load. ADR 0014 amendment A1: each Initialize is
        // bounded by its step deadline, which carries the deployment's
        // `timeouts.initialize` (or the operator's override); this is only the
        // ceiling, the largest request deadline a host may declare.
        initialize_timeout: Duration::from_secs(3600),
        // Spec §5: what a terminated process group is given before it is killed.
        terminate_grace: Duration::from_secs(15),
        // SPEC §6.3: a Stop drains accepted requests for the same bound a
        // switch does before it terminates.
        stop_drain_timeout: switch_drain_timeout,
        // SPEC §6.5 (W5): the document's idle policy, off unless named.
        idle: keystone_store::ordinary_lifecycle::park::IdlePolicy {
            ready_idle_ms: idle.ready_idle.map(|d| d.as_millis() as i64),
            parked_idle_ms: idle.parked_idle.map(|d| d.as_millis() as i64),
        },
        // ADR 0033 §§9, 10 (lifecycle design §9): a host that starts with
        // `lmcache: off` or `retention: zero` stops, after adoption, every
        // instance here whose launch runs a server.
        retire_lmcache: lmcache_forbidden(&declared_host)
            .map(|reason| (declared_host.name.clone(), reason)),
        ..Default::default()
    };
    // ADR 0008 (owner decision 2026-09-23): register each installation (its
    // version and a digest over its files) as a host agent does at start; each
    // Initialize measures the one its profile names again for drift. Bounded,
    // reads files only, and a failure is `unmeasured`, never a refusal.
    let embedded = {
        let (named, fingerprint, inventory, shape, models) = (
            named.clone(),
            environment_fingerprint.clone(),
            inventory.clone(),
            gpu_shape.clone(),
            models.clone(),
        );
        let engine_ports = role.engine_ports;
        let groups = role.groups.clone();
        let stated = stated_host.clone();
        tokio::task::spawn_blocking(move || {
            crate::standalone_engines::EmbeddedHost::new(
                named,
                fingerprint,
                capacity_bytes,
                inventory,
                shape,
                models,
                engine_ports,
                groups,
                stated,
                held_out_profiles,
            )
        })
        .await
        .map_err(|_| StartError::Deploy("installation registration did not finish".into()))?
    };
    let bindings: Arc<dyn EngineBindings> = Arc::new(
        keystone_controller::installation_gate::InstalledBindings::new(
            // Discrete GPU design §6: engines on a device domain are sized
            // against the total of the card the boot sample observed.
            provider.bindings_for_host(
                system_clock(),
                state_dir.join("logs"),
                role.runtime_dir.clone(),
                device_totals(&gpu_shape),
                memory.clone(),
                Some(declared_host.clone()),
            ),
            embedded.installations(),
        ),
    );
    // ADR 0014 §7 (WE3): the embedded host measures pending checkpoint digests
    // with the verifier its launches use, so they share one stat cache.
    let mut supervision = crate::shutdown::Supervision::new();
    if let Some(checkpoints) = bindings.checkpoint_verifier() {
        // ADR 0014 §7 (amendment of 2026-10-08): the embedded host's own
        // policy on trusting a declared digest (flag > env > YAML > default).
        checkpoints.set_declared_trust(models.trust_declared_digest);
        supervision.supervise(
            keystone_controller::checkpoint_digests::CheckpointDigests::new(
                owner.clone(),
                keystone_controller::checkpoint_digests::LocalDigests::new(checkpoints),
            )
            .spawn_until(supervision.cancel_signal()),
        );
    }
    // ADR 0008 (owner decision 2026-09-25): declared remote sources are
    // materialized by the embedded host into its sources store
    // (`<model_store>/sources` unless `host.model_sources.path` names
    // another), exactly as an enrolled host does; activation and the
    // checkpoint digest wait for the verified copy (ADR 0014 §7).
    {
        let root = models.policy.root(&models.models_root).to_path_buf();
        let secrets = Some(state_dir.join("secrets"));
        let store = match provider.model_source_origin() {
            Some(origin) => keystone_agent::sources::SourceStore::with_loopback_origin(
                &root,
                models.policy.clone(),
                secrets,
                &origin,
            ),
            None => {
                keystone_agent::sources::SourceStore::new(&root, models.policy.clone(), secrets)
            }
        };
        supervision.supervise(
            keystone_controller::model_sources::SourceMaterializer::new(
                owner.clone(),
                keystone_controller::model_sources::LocalSources::new(store),
            )
            .spawn_until(supervision.cancel_signal()),
        );
    }
    // ADR 0007 (found live 2026-09-23, matrix M33): credit the engines
    // already resident here instead of charging them twice. ADR 0033 §6, A1:
    // the same per-process sample measures the LMCache servers' GPU memory.
    let residency = keystone_agent::process_residency::ResidencySampler::nvidia();
    // ADR 0035 §8 / SPEC §7.2: an adopted engine can outlive its original
    // parent; recorded runtime identities are owned, not outside holders.
    residency.set_owned_processes({
        let owner = owner.clone();
        Arc::new(move || owner.lock().ok()?.store().retained_processes().ok())
    });
    let coordinator = OwnedCoordinator::spawn_resolved(
        owner.clone(),
        Arc::new(
            // SPEC §7.2 / ADR 0019: host domains from host memory, each device
            // domain from its GPU; an unobserved device closes admission there.
            HostMemoryObservation::with_domains(crate::host_observation::observed_domains(
                &declared_host.domains,
            ))
            .with_memory_reader(memory.clone())
            .with_gpu_sampler(gpu.clone())
            .with_process_residency(residency.clone()),
        ),
        system_clock(),
        options,
        bindings,
        provider.tools_factory(),
    )?;
    // ADR 0040 §§2, 7: the role's one session verifier, on its own store
    // connection. Opening it deletes the sessions and sign-in links another
    // admin token issued, then loads the session table.
    let session_verifier = keystone_management::ui_sessions::SessionVerifier::open_owned(
        credentials,
        keystone_controller::ownership::OwnedStoreConnection::open(owner.clone())?,
    )?;
    // SPEC §4.3 (P3): the Ready engines a previous run left running are adopted
    // by the coordinator at start; this supervisor re-proves each one locally
    // before dispatch reopens.
    supervision.supervise(
        keystone_controller::local_readiness::LocalReadiness::on_host(
            owner.clone(),
            lmcache_forbidden(&declared_host).is_some(),
        )
        .spawn_until(supervision.cancel_signal()),
    );
    // SPEC §13.2 (W13): an embedded engine that exits is closed and settled with
    // verified cleanup. Supervised with readiness, so it ends with it.
    supervision.supervise(
        keystone_controller::engine_exit::EngineExits::new(coordinator.commands())
            .with_process_residency(residency.clone())
            .spawn_local_until(supervision.cancel_signal()),
    );
    let configuration = Arc::new(
        keystone_management::configuration::SharedConfigurationSource::new_shared(
            owner.clone(),
            embedded.shared_document(),
            "standalone",
        )
        .map_err(|_| StartError::Deploy("management configuration unavailable".into()))?
        // SPEC §7.2 / ADR 0014 A25: resolve fixed shares from admission's
        // fresh physical-domain observation, not the configured budget.
        .with_observations(coordinator.commands())
        .with_memory_reader(memory.clone()),
    );
    // ADR 0019 (upgrade of a generated policy): a machine whose shape changed
    // since the stored policy was generated gets its policy replaced here,
    // before it is published; charged engines are stopped with verified
    // cleanup first, exited engine installations are reconciled through host
    // exit proof (ADR 0044 §4), and deployments are re-sized for the new shape.
    let reconcile_installers = engines.as_ref().map(|engines| {
        let target = keystone_agent::host_admin::Target {
            role_document: path.clone(),
            kind: keystone_agent::host_admin::RoleKind::Standalone,
            engines: engines.clone(),
            state_dir: state_dir.to_path_buf(),
            socket: state_dir.join(keystone_agent::control_socket::SOCKET_NAME),
        };
        let host_id = declared_host.name.clone();
        let owner = owner.clone();
        let inspections = supervision.installer_inspections();
        let install = models.install.clone();
        move || async move {
            let transport = crate::standalone_engines::install_transport_for(
                target,
                host_id.clone(),
                None,
                install,
            );
            keystone_management::engine_install_dispatch::reconcile_charged_once(
                owner,
                host_id,
                transport,
                &inspections,
            )
            .await;
        }
    });
    let migration = crate::policy_migration::migrate_with_installer_reconcile(
        &coordinator.commands(),
        configuration.as_ref(),
        // Issue 384: the migration's observations come from the start's own
        // policy path: the GPU first, host memory last, no residency query.
        &crate::host_observation::PolicyObservation(
            HostMemoryObservation::with_domains(crate::host_observation::observed_domains(
                &declared_host.domains,
            ))
            .with_memory_reader(memory.clone())
            .with_gpu_sampler(gpu.clone()),
        ),
        &declared_host,
        switch_drain_timeout + Duration::from_secs(60),
        reconcile_installers,
    )
    .await?;
    // SPEC §10, ADR 0013 §8 (W10): one switcher for request-driven switching
    // and the operator's `start --evict`, so both take the same host turns.
    let switcher = Arc::new(keystone_controller::switching::Switcher::new(
        coordinator.commands(),
        keystone_controller::switching::SwitchOptions {
            drain_timeout: switch_drain_timeout,
            ..Default::default()
        },
    ));
    let source = Arc::new(
        keystone_management::actions::OwnedActionSource::new(
            configuration.clone(),
            coordinator.commands(),
        )
        .map_err(|_| StartError::Deploy("management actions unavailable".into()))?
        .with_switcher(switcher.clone()),
    );
    // SPEC §13.3 / T21: an instance's engine log, read in-process from the
    // embedded host's log directory (no agent session in a standalone role).
    let engine_logs = keystone_management::engine_log::StandaloneEngineLogs::new(
        owner.clone(),
        state_dir.join("logs"),
    );
    // SPEC §4.2: the same host and engine inventory a server serves, for the
    // one embedded host: its published document (so `engine add` shows at
    // once) and its memory as observed now (one `/proc` read, plus a bounded
    // GPU sample on a discrete-GPU host).
    // SPEC §§10, 17 (owner decision 2026-10-08): the load read below reads the
    // same store.
    let load_owner = owner.clone();
    // SPEC §7.2: set once the policy is published below.
    let memory_warnings = Arc::new(std::sync::OnceLock::new());
    let standalone_host = keystone_management::hosts::StandaloneHost {
        host_id: declared_host.name.clone(),
        document: {
            let embedded = embedded.clone();
            Arc::new(move || embedded.document())
        },
        installations: embedded.installations(),
        domains: {
            let observed = crate::host_observation::observed_domains(&declared_host.domains);
            let (memory, gpu, residency) = (memory.clone(), gpu.clone(), residency.clone());
            Arc::new(move || {
                let (observed, memory, gpu, residency) = (
                    observed.clone(),
                    memory.clone(),
                    gpu.clone(),
                    residency.clone(),
                );
                Box::pin(async move {
                    let kinds = observed.clone();
                    let Ok((observations, source)) = HostMemoryObservation::with_domains(observed)
                        .with_memory_reader(memory)
                        .with_gpu_sampler(gpu)
                        .with_process_residency(residency)
                        .observe_sourced()
                        .await
                    else {
                        return Vec::new();
                    };
                    observations
                            .into_iter()
                            .map(|o| {
                                let device = kinds.iter().any(|d| {
                                    matches!(d, crate::host_observation::ObservedDomain::Device { domain, .. } if *domain == o.domain)
                                });
                                keystone_management::hosts::standalone_domain(o, device, &source.token())
                            })
                            .collect()
                })
            })
        },
        memory_warnings: memory_warnings.clone(),
    };
    // SPEC §17 (M80): the router's per-request latency distributions.
    let inflight = Arc::new(keystone_router::admission::InFlight::default());
    inflight.latency.set_timing_header(timing_header);
    // SPEC §§10, 17 (D9, owner decision 2026-10-08): the embedded engines'
    // load, sampled in process as a host agent samples its own (loopback
    // `/metrics` each second, SGLang's running limit once per launch) under the
    // embedded host's name. The management load read and the router's
    // instance choice read it.
    let embedded_load = {
        let inflight = inflight.clone();
        keystone_controller::embedded_load::EmbeddedLoad::new(
            load_owner.clone(),
            declared_host.name.clone(),
            Arc::new(move |deployment: &str, generation: i64| {
                inflight.instance_in_flight(deployment, generation)
            }),
        )
        .map_err(|error| StartError::Deploy(error.to_string()))?
    };
    let engine_load = embedded_load.table();
    // SPEC §17 (M80): the engine histograms the embedded samples carry, read
    // with the router's series as a server reads a host's (found live
    // 2026-10-10: standalone showed router series only). The embedded engine
    // has no host ingress, so there is no ingress tier. The timing header
    // names the engine family from the same table.
    let engine_latency = embedded_load.latency_table();
    inflight.latency.set_host_latency(engine_latency.clone());
    let latency = {
        let recorder = inflight.latency.clone();
        Arc::new(move |deployment: Option<&str>| {
            keystone_router::timing::latency_report(
                &recorder,
                &engine_latency.snapshot(deployment),
                deployment,
            )
        })
    };
    supervision.supervise(embedded_load.spawn_until(supervision.cancel_signal()));
    let load = crate::remote_roles::load_source(load_owner, inflight.clone(), engine_load.clone());
    // ADR 0018 §4, §5: removal retires through the store, as a server does.
    let retirements = Arc::new(keystone_management::engines::StoreRetirements::new(
        source.clone(),
    ));
    // Design §9: the inference listener's bind and authentication, set when
    // the caller serves it (`App::inference_router`), for status.
    let inference_listener =
        Arc::new(keystone_management::inference_listener::InferenceListenerView::default());
    // ADR 0037 §13: the role's tracing, read live by status.
    {
        let tracing = tracing.clone();
        inference_listener.set_tracing(Arc::new(move || crate::role_tracing::status(&tracing)));
    }
    // ADR 0040 §10: the API and local CLI share one in-process control
    // handler and its mutation lock.
    let engine_control = engines.as_ref().map(|engines| {
        crate::standalone_engines::StandaloneControl::new(
            engines.clone(),
            provider.clone(),
            embedded.clone(),
            retirements,
            coordinator.commands(),
            declared_host.name.clone(),
        )
    });
    let host_admin = match (&engines, &engine_control) {
        (Some(engines), Some(control)) => {
            let role_document = path.clone();
            Some(Arc::new(crate::standalone_engines::StandaloneAdmin {
                control: control.clone(),
                target: keystone_agent::host_admin::Target {
                    role_document,
                    kind: keystone_agent::host_admin::RoleKind::Standalone,
                    engines: engines.clone(),
                    state_dir: state_dir.to_path_buf(),
                    socket: state_dir.join(keystone_agent::control_socket::SOCKET_NAME),
                },
                owner: owner.clone(),
                inspections: supervision.installer_inspections(),
                recovery: Default::default(),
                observation: Default::default(),
                // Owner rule 2026-09-25: flag > environment > `host:` block.
                install: models.install.clone(),
            }))
        }
        _ => None,
    };
    let controller = Arc::new(
        CoordinatorLifecycle::new(coordinator.commands())
            .with_switcher(switcher.clone())
            .with_embedded_load(engine_load)
            .with_group_stall_timeout(group_stall_timeout)
            // ADR 0037 §4: activation traces and their steps.
            .with_tracing(tracing.clone()),
    );
    let deps = keystone_router::RouterDeps {
        controller: controller.clone(),
        // Spec §3: a leased port and a per-launch key belong to one launch, so the
        // forwarder is built from what the coordinator recorded for the launch that
        // is running rather than from a table assembled at boot.
        forwards: Arc::new(keystone_router::forwarders::LiveForwarders::new(
            controller.clone(),
        )),
        limits: keystone_router::QueueLimits {
            // SPEC §10 (#240): only the undeclared-setting default. The
            // coordinator projects each deployment's configured bound live.
            max_requests_per_deployment: keystone_domain::launch::MAX_REQUESTS_PER_DEPLOYMENT
                as usize,
            max_buffered_bytes_total: 64 * 1024 * 1024,
        },
        inference_keys: Some(session_verifier.inference_keys.clone()),
        inflight,
        activation_join: Arc::new(keystone_router::WakeJoin::new()),
        tracing,
    };
    // ADR 0053: private artifact staging and durable job state for `/v1/videos`.
    let video_store = keystone_store::Store::open(&db_path)
        .map_err(|error| StartError::Deploy(format!("video job store unavailable: {error}")))?;
    let video_artifacts = keystone_store::video_artifacts::VideoArtifactStore::open(
        server_dir.join("video_artifacts"),
    )
    .map_err(|error| StartError::Deploy(format!("video artifact store unavailable: {error}")))?;
    let video_service = Arc::new(
        keystone_router::videos::VideoService::new(
            Arc::new(std::sync::Mutex::new(video_store)),
            video_artifacts,
            keystone_router::videos::VideoServiceConfig::default(),
        )
        .map_err(|error| {
            StartError::Deploy(format!("video service failed to initialize: {error}"))
        })?,
    );
    supervision.supervise(video_service.spawn_sweeper_until(supervision.cancel_signal()));
    let router = keystone_router::serve_router_with_videos(deps.clone(), video_service.clone());
    // ADR 0040 §12 / KTD13: share lifecycle, wake joins and metrics, but
    // never resolve an inference credential on behalf of the browser.
    let admission = crate::shutdown::Admission::new();
    let playground = keystone_management::playground::router(admission.gate(
        keystone_router::serve_router_with_videos(
            keystone_router::RouterDeps {
                inference_keys: None,
                ..deps.clone()
            },
            video_service.clone(),
        ),
    ));
    // ADR 0040 §2: every management route is authorized at one point.
    let management = keystone_management::compose::standalone(
        session_verifier,
        management_listener.public_address.as_deref(),
        keystone_management::compose::StandaloneRoutes {
            ui: keystone_webui::router(),
            playground,
            host_admin: match &host_admin {
                Some(admin) => admin.clone(),
                None => Arc::new(keystone_management::host_admin::UnavailableHostAdmin),
            },
            actions: source,
            // ADR 0040 §9: pin with this host's resolved document settings.
            check_sources: Arc::new(keystone_management::check::StandaloneSources(Arc::new(
                keystone_agent::host_admin::CachedSourcePinner::new(
                    models.policy.clone(),
                    models.models_root.clone(),
                    Arc::new(|name| std::env::var(name).ok()),
                )
                .with_secrets_dir(Some(state_dir.join("secrets"))),
            ))),
            // SPEC §4.3: the embedded host drains by its published name or
            // the `standalone` alias the CLI uses.
            host_names: vec![declared_host.name.clone(), "standalone".to_owned()],
            // ADR 0008: the registered installation, shown by standalone status.
            installations: embedded.installations(),
            engine_logs,
            owner,
            host: standalone_host,
            latency,
            load,
            inference_listener: inference_listener.clone(),
        },
    );
    // Publish the ceiling before anything can be admitted against it. A deployment
    // cannot be qualified until the host has said what it will allow, and the policy
    // is imported with the observation that justifies it rather than on its own.
    {
        // The same source the coordinator will observe through, so the policy and
        // the evidence for it cannot disagree about what a domain is called.
        // Issue 384: the policy path (GPU first, host memory last, no residency
        // query), so no reading is aged by an unrelated wait, and one clock
        // reading serves the guard and the store alike.
        let observations = crate::host_observation::PolicyObservation(
            HostMemoryObservation::with_domains(crate::host_observation::observed_domains(
                &declared_host.domains,
            ))
            .with_memory_reader(memory.clone())
            .with_gpu_sampler(gpu.clone()),
        )
        .observe(declared_host.name.clone())
        .await
        .map_err(|error| StartError::Deploy(error.to_string()))?;
        let now = coordinator
            .commands()
            .now_ms()
            .map_err(|error| StartError::Deploy(error.to_string()))?;
        // A card that answered at start but not for this reading is the same
        // refusal, naming the telemetry, not an invalid observation.
        crate::boot_gpu::ensure_devices_observed(
            &declared_host,
            &observations,
            now,
            "when the role published its policy",
            &migration.written(),
        )?;
        controller
            .publish_resource_policy_at(&declared_host, &observations, now)
            .map_err(|error| StartError::Deploy(error.to_string()))?;
        // SPEC §7.2 (found live 2026-10-09): limits accepted because they fit
        // the total may still exceed the memory available now; a deployment
        // near the limit is then refused until memory is freed. Warned, with
        // the figures, in the log and in status; never refused for.
        let warnings = coordinator
            .commands()
            .read(|store| {
                Ok(store
                    .memory_headroom_warnings(&declared_host.name, &observations)
                    .unwrap_or_default())
            })
            .unwrap_or_default();
        for warning in &warnings {
            keystone_domain::role_log::notice(keystone_domain::role_log::Level::Warning, warning);
        }
        let _ = memory_warnings.set(warnings);
    }
    // T52 — SPEC §§7.2, 8.2; ADR 0014 A25: the persisted source is
    // re-accepted as a new revision, after ordinary verified cleanup.
    let share_notices = crate::standalone_config::rebase_fixed_shares(
        &coordinator.commands(),
        configuration.as_ref(),
        &declared_host,
        switch_drain_timeout + Duration::from_secs(60),
        &memory,
    )
    .await?;
    // ADR 0018 §4, §5 (review decisions I2, I3): standalone keeps a removed
    // profile out of placement and never lets an abandoned retirement wedge a
    // name, as a server does: expiry at start and while running, and the
    // embedded host's profiles recorded as its publication.
    crate::standalone_engines::publish_at_start(
        &coordinator.commands(),
        &declared_host.name,
        &embedded.profiles(),
    )
    .map_err(StartError::Deploy)?;
    // SPEC §6.5, §10: the embedded host's activation policy
    // (`host.lifecycle.activation`, validated by `check_honoured`), recorded
    // at every start as a server records a host's with its publication, so a
    // start that no longer states it is on demand again.
    let activation = keystone_config::remote_roles::host_activation(&stated_host)?;
    coordinator
        .commands()
        .read(|store| store.record_host_activation(&declared_host.name, activation))
        .map_err(|error| StartError::Deploy(error.to_string()))?;
    supervision.supervise(tokio::spawn(crate::standalone_engines::expire_retirements(
        coordinator.commands(),
        supervision.cancel_signal(),
    )));
    // SPEC §10 step 1, §16.2 (W10 gap b): waiting requests are bounded by the
    // embedded host's published `resource_policy.queue`.
    if let Some(queue) = controller
        .queue_policy()
        .map_err(|error| StartError::Deploy(error.to_string()))?
    {
        deps.inflight
            .waiting
            .set_limits(crate::remote_roles::wait_limits(&queue));
    }
    // ADR 0018 §3, §5: the local control channel `keystone engine add` and
    // `remove` use, bound only inside the role's 0700 state directory. A
    // socket that cannot be bound (unsafe directory, path too long, another
    // role, no engines file) is reported and the role runs without it, so
    // `engine add` answers `agent_unreachable` and takes effect at start.
    let mut config_notices = config_notices;
    // Issue 384: a failed GPU reading that nothing here required is said first.
    config_notices.extend(gpu_warning);
    config_notices.extend(migration.notices);
    config_notices.extend(share_notices);
    match &engines {
        None => config_notices.push(
            "engine control socket not served: neither XDG_CONFIG_HOME nor HOME is set, \
             so there is no engines.yaml to reload"
                .into(),
        ),
        Some(_) => {
            let socket = state_dir.join(keystone_agent::control_socket::SOCKET_NAME);
            match keystone_agent::control_socket::ControlServer::bind(&socket) {
                Ok(server) => {
                    let handler = engine_control.clone().ok_or_else(|| {
                        StartError::Deploy("engine control handler is unavailable".into())
                    })?;
                    // SAFETY: geteuid has no preconditions and cannot fail.
                    let uid = unsafe { libc::geteuid() };
                    // Supervised: it stops, and removes its file, with the role.
                    supervision.supervise(tokio::spawn(server.serve(
                        handler,
                        uid,
                        supervision.cancel_signal(),
                    )));
                }
                Err(failure) => config_notices.push(format!(
                    "engine control socket unavailable ({failure}); `keystone engine add` \
                     takes effect when the role restarts"
                )),
            }
        }
    }
    Ok(App {
        controller,
        _coordinator: coordinator,
        store,
        host: embedded,
        capacity_bytes,
        gpu_shape,
        router,
        video_service,
        management,
        admission,
        deps,
        supervision,
        installer_recovery: host_admin,
        switcher,
        config_notices,
        inference_bind,
        management_bind: management_listener.bind,
        inference_auth,
        inference_listener,
    })
}

/// SPEC §13.3: the protected file is read once at boot. Only digests
/// survive the read, including the initial inference key's import digest.
fn read_management_credentials(
    state_dir: &Path,
) -> Result<keystone_management::ManagementCredentials, StartError> {
    let text = std::fs::read_to_string(credentials_path(state_dir))
        .map_err(|_| StartError::MissingCredentials)?;
    let field = |prefix: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(prefix))
            .ok_or(StartError::MissingCredentials)
    };
    keystone_management::ManagementCredentials::from_trusted_resolver(
        field("admin_token: ")?,
        field("api_key: ")?,
    )
    .map_err(|_| StartError::MissingCredentials)
}

fn normalize_standalone_host_policy(
    host: &serde_json::Value,
) -> Result<keystone_config::effective::HostPolicy, keystone_config::ConfigError> {
    keystone_config::effective::normalize_host_policy(host).map_err(|mut error| {
        if error.path.starts_with("resource_policy.") {
            error.path.insert_str(0, "host.");
            error.detail = error
                .detail
                .split("host.resource_policy.")
                .map(|part| part.replace("resource_policy.", "host.resource_policy."))
                .collect::<Vec<_>>()
                .join("host.resource_policy.");
        }
        error
    })
}

pub fn dispatch(command: &CliCommand) -> Result<Infallible, StructuredError> {
    Err(StructuredError::not_yet_implemented(&command.label()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_preserves_non_resource_error_paths() {
        let mut host = crate::standalone_config::host_policy(
            &[],
            "environment",
            32 << 30,
            None,
            &keystone_agent::gpu_memory::HostShape::NoGpu,
            (20_000, 20_100),
        );
        host["kind"] = serde_json::json!("invalid");
        host["model_store"] = serde_json::json!({"path": "/models"});
        let error = normalize_standalone_host_policy(&host).unwrap_err();
        assert_eq!(error.path, "host");
    }

    // T03 T19 T47: every editable diagnostic points into the source document.
    #[test]
    fn standalone_document_bound_paths_round_trip() {
        use keystone_config::{parse_strict, ConfigError, ConfigErrorCode};
        use serde_json::json;

        let validate = |document: &serde_json::Value| {
            let document = parse_strict(ConfigKind::Standalone, &document.to_string())?;
            keystone_config::standalone::check_honoured(
                &document,
                Path::new("/state/config"),
                Path::new("/state"),
            )?;
            let stated = &document["host"];
            let mut host = crate::standalone_config::host_policy(
                &[],
                "environment",
                32 << 30,
                None,
                &keystone_agent::gpu_memory::HostShape::NoGpu,
                (20_000, 20_100),
            );
            host["model_store"] = json!({"path": "/models"});
            crate::standalone_config::apply_stated_queue(&mut host, stated);
            crate::standalone_config::apply_stated_memory(&mut host, stated, 32 << 30).map_err(
                |detail| {
                    ConfigError::new(
                        ConfigErrorCode::UnsupportedCombination,
                        "host.resource_policy.memory.system",
                        detail,
                    )
                },
            )?;
            normalize_standalone_host_policy(&host)
        };
        let document = json!({
            "schema_version": 1, "kind": "standalone", "name": "local",
            "host": {"resource_policy": {
                "queue": {
                    "max_pending_per_deployment": 0,
                    "max_pending_total": 16384,
                    "max_buffered_bytes_total": "1B",
                    "request_deadline": "3600000ms",
                    "admission_window": "1ms",
                    "stream_idle_timeout": "1000ms"
                },
                "parked_growth_limit": "auto",
                "memory": {"system": {
                    "managed_limit": "auto", "free_reserve": "auto",
                    "host_kv_limit": "auto", "parked_limit": "auto"
                }}
            }}
        });
        validate(&document).unwrap();
        for (field, invalid, repaired) in [
            ("queue.max_buffered_bytes_total", json!("1.5B"), json!("1B")),
            ("queue.request_deadline", json!("1.5ms"), json!("3600000ms")),
            ("queue.max_pending_per_deployment", json!(4097), json!(4096)),
            ("queue.max_pending_total", json!(0), json!(1)),
            (
                "queue.max_buffered_bytes_total",
                json!("536870913B"),
                json!("536870912B"),
            ),
            (
                "queue.request_deadline",
                json!("3600001ms"),
                json!("3600000ms"),
            ),
            ("queue.admission_window", json!("30001ms"), json!("30000ms")),
            ("queue.stream_idle_timeout", json!("999ms"), json!("1000ms")),
            ("parked_growth_limit", json!("10001%"), json!("10000%")),
            ("memory.system.managed_limit", json!("0B"), json!("auto")),
            ("memory.system.free_reserve", json!("100%"), json!("auto")),
            ("memory.system.host_kv_limit", json!("-1B"), json!("auto")),
            ("memory.system.parked_limit", json!("-1B"), json!("auto")),
        ] {
            let path = format!("host.resource_policy.{field}");
            let pointer = format!("/{}", path.replace('.', "/"));
            let mut refused = document.clone();
            *refused.pointer_mut(&pointer).unwrap() = invalid;
            let error = validate(&refused).unwrap_err();
            assert_eq!(error.path, path, "{error}");
            assert!(error.to_string().contains(&format!("`{path}`")));
            assert!(!error.detail.contains("host.host."), "{error}");
            *refused.pointer_mut(&pointer).expect("printed path exists") = repaired;
            validate(&refused).unwrap_or_else(|error| panic!("{path}: {error}"));
        }

        for (field, other, invalid, other_value, repaired) in [
            (
                "max_pending_per_deployment",
                "max_pending_total",
                json!(101),
                json!(100),
                json!(100),
            ),
            (
                "admission_window",
                "request_deadline",
                json!("101ms"),
                json!("100ms"),
                json!("100ms"),
            ),
        ] {
            let mut refused = document.clone();
            let path = format!("host.resource_policy.queue.{field}");
            let other_path = format!("host.resource_policy.queue.{other}");
            refused["host"]["resource_policy"]["queue"][field] = invalid;
            refused["host"]["resource_policy"]["queue"][other] = other_value;
            let error = validate(&refused).unwrap_err();
            assert_eq!(error.path, path);
            assert!(error.detail.contains(&other_path), "{error}");
            assert!(refused
                .pointer(&format!("/{}", other_path.replace('.', "/")))
                .is_some());
            *refused
                .pointer_mut(&format!("/{}", error.path.replace('.', "/")))
                .unwrap() = repaired;
            validate(&refused).unwrap();
        }

        // The standalone port parser reports the range object, whose two
        // endpoints are both editable in the same document.
        for invalid in [
            json!({"start": 0, "end": 20100}),
            json!({"start": 20000, "end": 19999}),
        ] {
            let mut refused = document.clone();
            refused["host"]["resource_policy"]["endpoint_port_range"] = invalid;
            let error = validate(&refused).unwrap_err();
            assert_eq!(error.path, "host.resource_policy.endpoint_port_range");
            let pointer = format!("/{}", error.path.replace('.', "/"));
            *refused.pointer_mut(&pointer).expect("printed path exists") =
                json!({"start": 20000, "end": 20100});
            validate(&refused).unwrap();
        }
    }

    // T17 (SPEC §10, owner decision 2026-10-18): the standalone role's
    // request ledger commits with synchronous=NORMAL, since every engine it
    // accounts for runs on its own machine.
    #[test]
    fn the_standalone_ledger_commits_for_local_engines_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir_in(std::env::var_os("HOME").unwrap()).unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let server = root.path().join("server");
        std::fs::create_dir(&server).unwrap();
        std::fs::set_permissions(&server, std::fs::Permissions::from_mode(0o700)).unwrap();
        let preparing = keystone_controller::ownership::CoordinatorStateLock::bootstrap(&server)
            .unwrap()
            .open()
            .unwrap();
        let owned = standalone_owned_state(preparing, SecretsKey::generate_ephemeral()).unwrap();
        assert_eq!(
            owned.store().request_ledger_sync(),
            keystone_store::RequestLedgerSync::LocalEnginesOnly
        );
    }

    // T41 T03 (ADR 0023 §2): only TensorFold's version is its last word, as
    // `engine add` records it; vLLM and SGLang publish what they print, so
    // the fingerprints pinned by earlier releases still match.
    #[test]
    fn only_tensorfold_publishes_the_last_word_of_its_version() {
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, printed: &str| {
            let path = dir.path().join(name);
            keystone_config::test_support::write_executable(
                &path,
                format!("#!/bin/sh\nprintf '{printed}'\n"),
                0o700,
            )
            .unwrap();
            path
        };
        let python = script("python3", "Python 3.12.3\\n");
        let vllm = script("vllm", "INFO loading\\n0.29.0\\n");
        let tensorfold = script("tensorfold", "tensorfold 0.6.0\\n\\n");
        assert_eq!(
            probe_fingerprint(&python, Engine::Sglang).unwrap(),
            "Python 3.12.3"
        );
        assert_eq!(
            probe_fingerprint(&vllm, Engine::Vllm).unwrap(),
            "INFO loading\n0.29.0"
        );
        assert_eq!(
            probe_fingerprint(&tensorfold, Engine::Tensorfold).unwrap(),
            "0.6.0"
        );
        assert_eq!(
            engine_version(Engine::Tensorfold, &tensorfold).unwrap(),
            String::from("0.6.0")
        );
        assert_eq!(
            engine_version(Engine::Sglang, &python).unwrap(),
            String::from("Python 3.12.3")
        );
    }

    // T37 (design §9): there is no constant key. Freshly created credentials
    // that cannot be read back are a start failure; readable ones give the
    // generated key.
    #[test]
    fn fresh_credentials_must_be_readable() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            read_management_credentials(dir.path()),
            Err(StartError::MissingCredentials)
        ));
        assert!(keystone_config::defaults::create_standalone_credentials(dir.path()).unwrap());
        let path = dir.path().join("identity/credentials");
        read_management_credentials(dir.path()).expect("both generated credentials are valid");
        let text = std::fs::read_to_string(&path).unwrap();
        let key = text
            .lines()
            .find_map(|line| line.strip_prefix("api_key: "))
            .unwrap();
        for corrupt in [
            text.lines()
                .filter(|line| !line.starts_with("api_key: "))
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
            text.replace(key, ""),
        ] {
            std::fs::write(&path, corrupt).unwrap();
            assert!(matches!(
                read_management_credentials(dir.path()),
                Err(StartError::MissingCredentials)
            ));
        }
    }

    // SPEC §§13.2, 15.2 / T03 T37: fresh-root preparation I/O failures keep the
    // generation refusal class, lock contention is a named ownership conflict
    // (exit 6), unsafe paths are invalid_config (exit 2), and genuine lock I/O
    // failures on prepared state remain internal (exit 13).
    #[test]
    fn startup_io_keeps_the_existing_fresh_and_prepared_exit_classes() {
        for errno in [libc::EROFS, libc::ENOSPC, libc::EIO] {
            for (fresh, exit, code) in [(true, 2, "invalid_config"), (false, 13, "internal")] {
                let error = startup_ownership_error(
                    keystone_controller::OwnedStateError::Ownership(
                        std::io::Error::from_raw_os_error(errno),
                    ),
                    fresh,
                );
                let structured = StructuredError::from(error);
                assert_eq!(structured.code, code);
                assert_eq!(structured.exit_code().0, exit);
            }
        }
        let unsafe_path = StructuredError::from(startup_ownership_error(
            keystone_controller::OwnedStateError::Ownership(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unsafe controller lock directory",
            )),
            false,
        ));
        assert_eq!(unsafe_path.code, "invalid_config");
        assert_eq!(unsafe_path.exit_code().0, 2);

        for fresh in [true, false] {
            let busy = StructuredError::from(startup_ownership_error(
                keystone_controller::OwnedStateError::Ownership(std::io::Error::from(
                    std::io::ErrorKind::WouldBlock,
                )),
                fresh,
            ));
            assert_eq!(busy.code, "controller_owned");
            assert_eq!(busy.exit_code().0, 6);
            assert!(
                busy.message
                    .contains("use the existing role or choose a different state directory"),
                "{}",
                busy.message
            );
        }
    }
}

#[cfg(test)]
mod inventory_tests;
