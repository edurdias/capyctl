//! ADR 0033 §1: LMCache in a registered engine environment.
//!
//! **Registration.** `keystone engine add` reads the one `lmcache-*.dist-info`
//! of the environment for LMCache's version and measures the `lmcache`
//! package tree into a `sha256:` digest with ADR 0008's machinery (bounded
//! walk, bytecode caches left out), recorded on the profile.
//!
//! **The launch-time check** is SPEC §8.1's probe by shape: it reads source
//! text of the registered environment within bounds and executes nothing (no
//! interpreter, no import). It passes when LMCache is 0.5.6 or a later 0.5.x
//! or 0.6.x release registered with the profile, its server entry point and the
//! server options Keystone renders are declared (the eviction watermark and
//! ratio included, ADR 0034 §4), the connector the engine needs is there,
//! and `cache_salt` is threaded from the engine to LMCache's object keys. For
//! a launch that renders engine-driven transfer (ADR 0034 §1) it also
//! verifies the server's `--supported-transfer-mode engine_driven` and that
//! the engine's connector reads `lmcache.mp.mp_transfer_mode`; a release
//! without them fails only such launches. For SGLang it verifies salt
//! support, not file presence, and never accepts the legacy SGLang connector
//! (owner input on LMCache issue 4825, 2026-10-22: the legacy path drops the
//! salt). A different digest from the registered one is drift, reported for
//! the caller to handle under `security.installation_drift` as for the engine
//! package.
//!
//! A pass is not qualification (AGENTS.md): the server's start and the
//! engine's start with the connector are the live checks.

use crate::installation::{
    dist_info, dist_info_version, interpreter, site_packages, site_packages_holding,
    FingerprintError, InstallationMeasurer,
};
use keystone_config::effective::Residency;
use keystone_config::engine_policy::Engine;
use keystone_config::lmcache::{
    engine_gate, lmcache_version_supported, server_transport, LmcacheOffReason,
    LmcacheRegistration, ServerTransport, TransferMode,
};
use serde::Serialize;
use std::io::Read;
use std::path::Path;

/// The LMCache package and its distribution name.
pub const PACKAGE: &str = "lmcache";
/// One source file the check reads; beyond it the shape is not read.
const MAX_SOURCE: u64 = 4 << 20;

/// LMCache measured in an environment (what `engine add` records).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LmcacheMeasurement {
    pub version: String,
    /// `sha256:<64 hex>` over the `lmcache` package tree (ADR 0008).
    pub digest: String,
    pub files: usize,
    pub bytes: u64,
}

impl LmcacheMeasurement {
    pub fn registration(&self) -> LmcacheRegistration {
        LmcacheRegistration::new(&self.version, &self.digest)
    }
}

/// A passing launch-time check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LmcacheInstall {
    /// The version the environment's dist-info declares now.
    pub version: String,
    /// The digest measured now.
    pub digest: String,
    /// ADR 0008: the measured digest differs from the registered one. The
    /// caller applies `security.installation_drift` (warn: LMCache is used
    /// and the drift shown; refuse: the launch is refused
    /// `installation_drift`) and journals it.
    pub drifted: bool,
    /// ADR 0034 (2026-11-11): this launch's vLLM sleep chain accepts
    /// `reset_connector=false` and drains pending stores before discarding KV.
    /// Launch-local evidence only; never a protocol capability or qualification.
    pub vllm_preserves_lmcache: bool,
}

/// A failing launch-time check: LMCache is off for the launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
#[error("{reason}: {detail}")]
pub struct LmcacheCheckFailure {
    pub reason: LmcacheOffReason,
    /// What was missing, by path relative to `site-packages` (never an
    /// absolute path), or the reason's sentence.
    pub detail: String,
}

impl LmcacheCheckFailure {
    fn new(reason: LmcacheOffReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            detail: detail.into(),
        }
    }

    fn check_failed(detail: impl Into<String>) -> Self {
        Self::new(LmcacheOffReason::CheckFailed, detail)
    }
}

/// ADR 0033 §1: LMCache in the environment of `executable`, read from files
/// only. `Ok(None)` when no `site-packages` of the environment holds
/// `lmcache`. An installation that is there but cannot be measured (more
/// than one `site-packages` or dist-info, no version, beyond the bounds) is
/// an error, and `engine add` records nothing for it.
pub fn measure_lmcache(
    measurer: &InstallationMeasurer,
    executable: &Path,
) -> Result<Option<LmcacheMeasurement>, FingerprintError> {
    let site = match site_packages_holding(PACKAGE, executable) {
        Ok(site) => site,
        Err(FingerprintError::NotFound) => return Ok(None),
        Err(other) => return Err(other),
    };
    let version = dist_info_version(&site, PACKAGE).ok_or(FingerprintError::NotFound)?;
    let (digest, files, bytes) = measurer.measure_tree(&site.join(PACKAGE))?;
    Ok(Some(LmcacheMeasurement {
        version,
        digest,
        files,
        bytes,
    }))
}

/// ADR 0033 §1: the launch-time check of a vLLM or SGLang profile's LMCache,
/// by shape. Reads files of the environment of `executable` (lexically, as
/// ADR 0018 §1) and executes nothing. `registered` is the profile's
/// `lmcache` registration; `residency` determines its transfer mode and whether
/// sleep-based parking must retain the external cache (ADR 0034 §1).
///
/// Reasons, first applicable wins: `engine_unsupported` (not vLLM or
/// SGLang), `not_installed`, `check_failed` (the installation is not one
/// readable dist-info), `version_unsupported`, `not_registered` (installed
/// after `engine add`), `check_failed` (a shape element missing, all of them
/// named), `sleep_clears_cache` (sleep discards the external cache). Drift is
/// reported in the pass.
pub fn check_lmcache(
    measurer: &InstallationMeasurer,
    engine: Engine,
    executable: &Path,
    registered: Option<&LmcacheRegistration>,
    residency: Residency,
) -> Result<LmcacheInstall, LmcacheCheckFailure> {
    if !matches!(engine, Engine::Vllm | Engine::Sglang) {
        let off = engine_gate(engine, "");
        return Err(LmcacheCheckFailure::new(
            LmcacheOffReason::EngineUnsupported,
            off.map_or_else(
                || LmcacheOffReason::EngineUnsupported.sentence().to_owned(),
                |off| off.detail,
            ),
        ));
    }
    let site = match site_packages_holding(PACKAGE, executable) {
        Ok(site) => site,
        Err(FingerprintError::NotFound) => {
            return Err(LmcacheCheckFailure::new(
                LmcacheOffReason::NotInstalled,
                LmcacheOffReason::NotInstalled.sentence(),
            ))
        }
        Err(FingerprintError::Ambiguous) => {
            return Err(LmcacheCheckFailure::check_failed(
                "more than one site-packages of the environment holds lmcache",
            ))
        }
        Err(other) => {
            return Err(LmcacheCheckFailure::check_failed(format!(
                "the site-packages holding lmcache could not be read ({other})"
            )))
        }
    };
    if dist_info(&site, PACKAGE).is_none() {
        return Err(LmcacheCheckFailure::check_failed(
            "site-packages holds no single lmcache-*.dist-info",
        ));
    }
    let version = dist_info_version(&site, PACKAGE).ok_or_else(|| {
        LmcacheCheckFailure::check_failed("lmcache-*.dist-info/METADATA declares no Version")
    })?;
    if !lmcache_version_supported(&version) {
        return Err(LmcacheCheckFailure::new(
            LmcacheOffReason::VersionUnsupported,
            format!(
                "LMCache {version} is installed; {}",
                LmcacheOffReason::VersionUnsupported.sentence()
            ),
        ));
    }
    let Some(registered) = registered else {
        return Err(LmcacheCheckFailure::new(
            LmcacheOffReason::NotRegistered,
            LmcacheOffReason::NotRegistered.sentence(),
        ));
    };
    // ADR 0034 amendment A6: the launch renders the registered version's transport.
    let Some(transport) = server_transport(&registered.version) else {
        return Err(LmcacheCheckFailure::new(
            LmcacheOffReason::VersionUnsupported,
            format!(
                "LMCache {} is registered; {}",
                registered.version,
                LmcacheOffReason::VersionUnsupported.sentence()
            ),
        ));
    };
    // A connector of the other line cannot reach the server the launch renders.
    if server_transport(&version) != Some(transport) {
        return Err(LmcacheCheckFailure::check_failed(format!(
            "LMCache {version} is installed but {} is registered, and they use different \
             request transports; register the engine again",
            registered.version
        )));
    }
    let engine_site = site_packages(engine, executable).map_err(|e| {
        LmcacheCheckFailure::check_failed(format!(
            "the site-packages holding {} could not be read ({e})",
            engine.name()
        ))
    })?;
    let bin = interpreter(executable)
        .and_then(|python| python.parent().map(Path::to_path_buf))
        .unwrap_or_default();
    let mut shape = Shape {
        lmcache: &site,
        engine: &engine_site,
        missing: Vec::new(),
    };
    shape.server(&bin, transport);
    shape.salt_in_lmcache();
    match engine {
        Engine::Vllm => shape.vllm(),
        _ => shape.sglang(),
    }
    if keystone_config::lmcache::transfer_mode(residency) == TransferMode::EngineDriven {
        shape.engine_driven(engine);
    }
    let preserves_sleep = !residency.parks()
        || match engine {
            Engine::Vllm => vllm_preserves_lmcache(&engine_site),
            _ => sglang_preserves_lmcache(&engine_site),
        };
    if !shape.missing.is_empty() {
        return Err(LmcacheCheckFailure::check_failed(shape.missing.join("; ")));
    }
    if !preserves_sleep {
        return Err(LmcacheCheckFailure::new(
            LmcacheOffReason::SleepClearsCache,
            "sleep clears the external LMCache cache or its preservation chain is unrecognized; \
             this installation cannot retain LMCache through deep or host_backed parking",
        ));
    }
    let (digest, _, _) = measurer.measure_tree(&site.join(PACKAGE)).map_err(|e| {
        LmcacheCheckFailure::check_failed(format!("LMCache's files could not be measured ({e})"))
    })?;
    Ok(LmcacheInstall {
        version,
        drifted: digest != registered.digest,
        digest,
        vllm_preserves_lmcache: engine == Engine::Vllm && residency.parks() && preserves_sleep,
    })
}

/// The shape elements found missing, each named by its file relative to
/// `site-packages`.
struct Shape<'a> {
    lmcache: &'a Path,
    engine: &'a Path,
    missing: Vec<String>,
}

/// Why a source file could not be read.
enum Unread {
    Absent,
    Other(&'static str),
}

/// One source file's text: a regular file (not followed through a link),
/// at most [`MAX_SOURCE`] bytes, UTF-8.
fn read_source(path: &Path) -> Result<String, Unread> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| Unread::Absent)?;
    if !metadata.is_file() {
        return Err(Unread::Other("is not a regular file"));
    }
    if metadata.len() > MAX_SOURCE {
        return Err(Unread::Other("is too large to read"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_SOURCE + 1).read_to_end(&mut bytes))
        .map_err(|_| Unread::Other("could not be read"))?;
    if bytes.len() as u64 > MAX_SOURCE {
        return Err(Unread::Other("is too large to read"));
    }
    String::from_utf8(bytes).map_err(|_| Unread::Other("is not UTF-8 text"))
}

impl Shape<'_> {
    fn note(&mut self, what: String) {
        self.missing.push(what);
    }

    /// `relative` under `site`, required: an absent or unreadable file is
    /// noted.
    fn required(&mut self, site: &Path, relative: &str) -> Option<String> {
        match read_source(&site.join(relative)) {
            Ok(text) => Some(text),
            Err(Unread::Absent) => {
                self.note(format!("{relative} is missing"));
                None
            }
            Err(Unread::Other(why)) => {
                self.note(format!("{relative} {why}"));
                None
            }
        }
    }

    /// `relative` under `site`, one of alternatives: only an unreadable
    /// file is noted.
    fn optional(&mut self, site: &Path, relative: &str) -> Option<String> {
        match read_source(&site.join(relative)) {
            Ok(text) => Some(text),
            Err(Unread::Absent) => None,
            Err(Unread::Other(why)) => {
                self.note(format!("{relative} {why}"));
                None
            }
        }
    }

    /// ADR 0033 §3: `lmcache server` and every option Keystone renders for it
    /// (`--host --port --transport --http-host --http-port --l1-size-gb
    /// --no-l1-use-lazy --eviction-policy LRU`, and ADR 0034 §4's
    /// `--eviction-trigger-watermark --eviction-ratio` for every launch), with
    /// `transport` among `--transport`'s choices (ADR 0034 amendment A6). In
    /// 0.5.x the request, transport and HTTP options are declared in
    /// `lmcache/v1/multiprocess/config.py` and the L1 size, its eager
    /// allocation (`--no-l1-use-lazy`: `--l1-use-lazy` is a boolean option
    /// defaulting on) and the eviction options in
    /// `lmcache/v1/distributed/config.py` (`add_storage_manager_args`); the
    /// `server` subcommand composes them.
    fn server(&mut self, bin: &Path, transport: ServerTransport) {
        let site = self.lmcache;
        const MP_CONFIG: &str = "lmcache/v1/multiprocess/config.py";
        if let Some(text) = self.required(site, MP_CONFIG) {
            for option in [
                "--host",
                "--port",
                "--transport",
                "--http-host",
                "--http-port",
            ] {
                if !declares_option(&text, option) {
                    self.note(format!("{MP_CONFIG} declares no {option} option"));
                }
            }
            // ADR 0034 amendment A6: 0.6.0rc1 offers gRPC alone.
            let rendered = transport.code();
            if declares_option(&text, "--transport")
                && !option_choices(&text, "--transport")
                    .is_some_and(|choices| choices.iter().any(|choice| choice == rendered))
            {
                self.note(format!(
                    "{MP_CONFIG} declares no --transport option with choice {rendered}"
                ));
            }
        }
        const STORAGE_CONFIG: &str = "lmcache/v1/distributed/config.py";
        if let Some(text) = self.required(site, STORAGE_CONFIG) {
            for option in [
                "--l1-size-gb",
                "--eviction-policy",
                "--eviction-trigger-watermark",
                "--eviction-ratio",
            ] {
                if !declares_option(&text, option) {
                    self.note(format!("{STORAGE_CONFIG} declares no {option} option"));
                }
            }
            if !text.contains("\"LRU\"") && !text.contains("'LRU'") {
                self.note(format!("{STORAGE_CONFIG} declares no LRU eviction policy"));
            }
            if !accepts_negated_flag(&text, "--l1-use-lazy") {
                self.note(format!(
                    "{STORAGE_CONFIG} declares no --no-l1-use-lazy option (--l1-use-lazy as BooleanOptionalAction)"
                ));
            }
        }
        self.entry_point(bin);
        const SERVER_COMMAND: &str = "lmcache/cli/commands/server.py";
        if let Some(text) = self.required(site, SERVER_COMMAND) {
            if !text.contains("\"server\"") && !text.contains("'server'") {
                self.note(format!("{SERVER_COMMAND} names no server subcommand"));
            }
            for composed in [
                "add_mp_server_args",
                "add_storage_manager_args",
                "add_http_frontend_args",
            ] {
                if !text.contains(composed) {
                    self.note(format!("{SERVER_COMMAND} does not compose {composed}"));
                }
            }
        }
    }

    /// The `lmcache` console script: declared in the dist-info's
    /// `entry_points.txt`, its module present and defining its function,
    /// and installed as `<environment>/bin/lmcache`.
    fn entry_point(&mut self, bin: &Path) {
        const ENTRY_POINTS: &str = "lmcache-*.dist-info/entry_points.txt";
        let target = dist_info(self.lmcache, PACKAGE)
            .and_then(|dist| read_source(&dist.join("entry_points.txt")).ok())
            .and_then(|text| console_script(&text, PACKAGE));
        match target {
            None => self.note(format!("{ENTRY_POINTS} declares no lmcache console script")),
            Some((module, function)) => {
                let relative = format!("{}.py", module.replace('.', "/"));
                let in_package = module == PACKAGE || module.starts_with("lmcache.");
                match in_package.then(|| self.required(self.lmcache, &relative)) {
                    None => self.note(format!(
                        "{ENTRY_POINTS} names {module}, outside the lmcache package"
                    )),
                    Some(None) => {}
                    Some(Some(text)) => {
                        if !defines_function(&text, &function) {
                            self.note(format!("{relative} defines no {function}()"));
                        }
                    }
                }
            }
        }
        if !std::fs::symlink_metadata(bin.join("lmcache")).is_ok_and(|m| m.is_file()) {
            self.note("bin/lmcache (the console script) is missing".to_owned());
        }
    }

    /// ADR 0034, 2026-12-01: 0.5.8 moves IPC keys into `common`.
    /// Follow the server's import, not an unrelated class at another path.
    fn ipc_key_source(&mut self, importer: &str) -> Option<(&'static str, String)> {
        const COMMON: &str = "lmcache/v1/common/custom_types.py";
        const LEGACY: &str = "lmcache/v1/multiprocess/custom_types.py";
        let common = imported_modules(importer)
            .iter()
            .any(|module| module == "lmcache.v1.common.custom_types.IPCCacheServerKey");
        let path = if common { COMMON } else { LEGACY };
        self.required(self.lmcache, path).map(|text| (path, text))
    }

    /// ADR 0033 §5: LMCache keys its objects by the salt: the IPC key the
    /// connectors send carries `cache_salt`, the object key declares it, and
    /// the server copies one into the other.
    fn salt_in_lmcache(&mut self) {
        let site = self.lmcache;
        const API: &str = "lmcache/v1/distributed/api.py";
        if let Some(text) = self.required(site, API) {
            let require_grouped = if let Some((path, key)) = self.ipc_key_source(&text) {
                if !class_declares_field(&key, "IPCCacheServerKey", "cache_salt") {
                    self.note(format!(
                        "no cache_salt support: {path} declares no cache_salt field on IPCCacheServerKey"
                    ));
                }
                path == "lmcache/v1/common/custom_types.py"
            } else {
                false
            };
            if !class_declares_field(&text, "ObjectKey", "cache_salt")
                && !identity_backed_salt(&text)
            {
                self.note(format!(
                    "no cache_salt support: {API} declares no cache_salt field on ObjectKey"
                ));
            }
            for function in ["ipc_key_to_object_keys", "ipc_key_to_grouped_object_keys"] {
                let body = function_body(&text, function);
                // The relocated 0.5.8 shape requires both conversion paths.
                if function == "ipc_key_to_grouped_object_keys"
                    && !require_grouped
                    && body.is_none()
                {
                    continue;
                }
                let copies = body.is_some_and(|body| {
                    body.lines().any(|line| {
                        let Some((name, source)) =
                            line.split('#').next().unwrap_or_default().split_once('=')
                        else {
                            return false;
                        };
                        let name = name.trim();
                        source.trim() == "ipc_key.cache_salt"
                            && !name.is_empty()
                            && name.chars().all(is_identifier)
                            && call_has_argument_value(body, "ObjectKey", "cache_salt", Some(name))
                    }) || call_has_argument_value(
                        body,
                        "ObjectKey",
                        "cache_salt",
                        Some("ipc_key.cache_salt"),
                    )
                });
                if !copies {
                    self.note(format!(
                        "no cache_salt support: {API} does not copy ipc_key.cache_salt into ObjectKey in {function}"
                    ));
                }
            }
        }
    }

    /// ADR 0033 §4: vLLM names `LMCacheMPConnector` by its module path, so
    /// its KV transfer configuration must accept `kv_connector_module_path`;
    /// the MP connector takes the request's salt.
    fn vllm(&mut self) {
        let site = self.lmcache;
        const CONNECTOR: &str = "lmcache/integration/vllm/lmcache_mp_connector.py";
        if let Some(text) = self.required(site, CONNECTOR) {
            if !defines_class(&text, "LMCacheMPConnector") {
                self.note(format!("{CONNECTOR} defines no class LMCacheMPConnector"));
            }
        }
        const METADATA: &str = "lmcache/integration/vllm/lmcache_mp_metadata.py";
        if let Some(text) = self.required(site, METADATA) {
            if !text.contains("request.cache_salt") {
                self.note(format!(
                    "no cache_salt support: {METADATA} does not take request.cache_salt"
                ));
            }
        }
        let engine = self.engine;
        const KV_TRANSFER: &str = "vllm/config/kv_transfer.py";
        if let Some(text) = self.required(engine, KV_TRANSFER) {
            if !class_declares_field(&text, "KVTransferConfig", "kv_connector_module_path") {
                self.note(format!(
                    "{KV_TRANSFER} declares no kv_connector_module_path on KVTransferConfig"
                ));
            }
        }
    }

    /// ADR 0033 §4, §5 (owner input 2026-10-22): SGLang through the unified
    /// LMCache integration only, which threads `cache_salt` end to end.
    fn sglang(&mut self) {
        let site = self.lmcache;
        const CONNECTOR: &str = "lmcache/integration/sglang/unified_lmcache_mp_connector.py";
        if let Some(text) = self.required(site, CONNECTOR) {
            if !defines_class(&text, "UnifiedLMCacheMPConnector") {
                self.note(format!(
                    "{CONNECTOR} defines no class UnifiedLMCacheMPConnector"
                ));
            }
            let direct = call_has_argument_value(
                &text,
                "IPCCacheServerKey",
                "cache_salt",
                Some("operation.cache_salt"),
            );
            let factory = call_has_argument_value(
                &text,
                "IPCCacheServerKey.from_token_ids",
                "cache_salt",
                Some("operation.cache_salt"),
            ) && self
                .ipc_key_source(&text)
                .and_then(|(_, source)| {
                    let class = class_body(&source, "IPCCacheServerKey")?;
                    let method = block_body(class, "    def from_token_ids")?;
                    Some(call_has_argument_value(
                        method,
                        "cls",
                        "cache_salt",
                        Some("cache_salt"),
                    ))
                })
                .unwrap_or(false);
            if !direct && !factory {
                self.note(format!(
                    "no cache_salt support: {CONNECTOR} builds no IPCCacheServerKey with cache_salt="
                ));
            }
        }
        let engine = self.engine;
        const RADIX: &str = "sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py";
        const UNIFIED: &str = "lmcache.integration.sglang.unified_lmcache_mp_connector";
        if let Some(text) = self.required(engine, RADIX) {
            let modules = imported_modules(&text);
            if !modules.iter().any(|m| m == UNIFIED) {
                self.note(format!("{RADIX} does not import {UNIFIED}"));
            }
            let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            if !compact.contains("cache_salt=req.cache_salt")
                && !compact.contains("build_cache_salt(req.cache_salt")
            {
                self.note(format!(
                    "no cache_salt support: {RADIX} does not pass req.cache_salt to LMCache"
                ));
            }
            for legacy in [
                "lmcache.integration.sglang.sglang_adapter",
                "lmcache.integration.sglang.multi_process_adapter",
            ] {
                if modules
                    .iter()
                    .any(|m| m == legacy || m.starts_with(&format!("{legacy}.")))
                {
                    self.note(format!(
                        "no cache_salt support: {RADIX} imports the legacy {legacy}"
                    ));
                }
            }
        }
        const REGISTRY: &str = "sglang/srt/mem_cache/registry.py";
        if let Some(text) = self.required(engine, REGISTRY) {
            if !selects_unified_radix_cache(&text) {
                self.note(format!(
                    "{REGISTRY} does not select lmcache_unified_radix_cache under enable_lmcache"
                ));
            }
        }
        // SGLang 0.5.22 declares its options in arg groups; earlier
        // releases in `server_args.py`. Either location counts.
        const MEMORY: &str = "sglang/srt/arg_groups/fields/memory.py";
        const SERVER_ARGS: &str = "sglang/srt/server_args.py";
        let sources: Vec<String> = [MEMORY, SERVER_ARGS]
            .into_iter()
            .filter_map(|relative| self.optional(engine, relative))
            .collect();
        for field in ["enable_lmcache", "lmcache_config_file"] {
            if !sources.iter().any(|text| declares_field(text, field)) {
                self.note(format!(
                    "SGLang declares no {field} option ({MEMORY} or {SERVER_ARGS})"
                ));
            }
        }
    }

    /// ADR 0034 §1: what engine-driven transfer needs, verified only for a
    /// launch that renders it. The server's `--supported-transfer-mode`
    /// offers `engine_driven` (`lmcache/v1/multiprocess/config.py`); vLLM's
    /// adapter takes `mp_transfer_mode` from its `lmcache.mp.`-prefixed extra
    /// configuration (`ExtraConfigDefault`); SGLang's unified connector reads
    /// `lmcache.mp.mp_transfer_mode` from its configuration file's
    /// `extra_config`.
    fn engine_driven(&mut self, engine: Engine) {
        let site = self.lmcache;
        const MP_CONFIG: &str = "lmcache/v1/multiprocess/config.py";
        let mode = TransferMode::EngineDriven.code();
        if let Some(text) = self.required(site, MP_CONFIG) {
            if !option_choices(&text, "--supported-transfer-mode")
                .is_some_and(|choices| choices.iter().any(|choice| choice == mode))
            {
                self.note(format!(
                    "{MP_CONFIG} declares no --supported-transfer-mode option with choice {mode}"
                ));
            }
        }
        match engine {
            Engine::Vllm => {
                const ADAPTER: &str = "lmcache/integration/vllm/vllm_multi_process_adapter.py";
                if let Some(text) = self.required(site, ADAPTER) {
                    if !class_body(&text, "ExtraConfigDefault")
                        .is_some_and(|body| assigns(body, "mp_transfer_mode"))
                    {
                        self.note(format!(
                            "{ADAPTER} declares no mp_transfer_mode in ExtraConfigDefault"
                        ));
                    }
                    let prefixed = text.lines().any(|line| {
                        line.strip_prefix("_EXTRA_CONFIG_KEY_PREFIX")
                            .and_then(|rest| rest.trim_start().strip_prefix('='))
                            .is_some_and(|value| {
                                matches!(value.trim(), "\"lmcache.mp.\"" | "'lmcache.mp.'")
                            })
                    });
                    if !prefixed {
                        self.note(format!(
                            "{ADAPTER} reads its extra configuration under no lmcache.mp. prefix"
                        ));
                    }
                }
            }
            _ => {
                const CONNECTOR: &str =
                    "lmcache/integration/sglang/unified_lmcache_mp_connector.py";
                const KEY: &str = "lmcache.mp.mp_transfer_mode";
                if let Some(text) = self.required(site, CONNECTOR) {
                    let code = compact_code(&text);
                    if !code.contains(&format!("get_extra_config_value(\"{KEY}\""))
                        && !code.contains(&format!("get_extra_config_value('{KEY}'"))
                    {
                        self.note(format!("{CONNECTOR} does not read {KEY}"));
                    }
                }
            }
        }
    }
}

/// ADR 0034: retained host drivers re-read the local sleep chain without
/// rehashing the LMCache package or changing any protocol/durable state.
pub fn vllm_sleep_preservation(executable: &Path) -> bool {
    site_packages(Engine::Vllm, executable).is_ok_and(|site| vllm_preserves_lmcache(&site))
}

/// ADR 0034, owner decision 2026-11-11: recognize the entire upstream
/// preservation chain, not a version string or a route parameter alone.
fn vllm_preserves_lmcache(site: &Path) -> bool {
    let source = |path: &str| read_source(&site.join(path)).unwrap_or_default();
    let route = source("vllm/entrypoints/serve/dev/sleep/api_router.py");
    let asynchronous = source("vllm/v1/engine/async_llm.py");
    let client = source("vllm/v1/engine/core_client.py");
    let core = source("vllm/v1/engine/core.py");
    let scheduler = source("vllm/v1/core/sched/scheduler.py");
    let method = |text: &str, class: &str, name: &str| {
        class_body(text, class)
            .and_then(|body| block_body(body, &format!("    def {name}")))
            .map(compact_code)
            .unwrap_or_default()
    };
    let sleep_route = block_body(&route, "async def sleep")
        .map(compact_code)
        .unwrap_or_default();
    let async_sleep = class_body(&asynchronous, "AsyncLLM")
        .and_then(|body| block_body(body, "    async def sleep"))
        .map(compact_code)
        .unwrap_or_default();
    let client_sleep = class_body(&client, "AsyncMPClient")
        .and_then(|body| block_body(body, "    async def sleep_async"))
        .map(compact_code)
        .unwrap_or_default();
    let sleep = method(&core, "EngineCore", "sleep");
    let pause = method(&core, "EngineCore", "pause_scheduler");
    let proc_pause = method(&core, "EngineCoreProc", "pause_scheduler");
    let finish = method(&core, "EngineCore", "_finish_pause");
    let reset = method(&core, "EngineCore", "_reset_caches");
    let scheduler_reset = method(&scheduler, "Scheduler", "reset_prefix_cache");
    let scheduler_requests = method(&scheduler, "Scheduler", "has_requests");
    compact_code(&route).contains("@router.post(\"/sleep\")")
        && sleep_route.contains("reset_connector:Annotated[bool,Query()]=True")
        && sleep_route.contains("engine_client(raw_request).sleep(level,mode,reset_connector)")
        && async_sleep.contains("self.engine_core.sleep_async(level,mode,reset_connector)")
        && client_sleep.contains("self.call_utility_async(\"sleep\",level,mode,reset_connector)")
        && sleep.contains("clear_prefix_cache=level>=1")
        && sleep.contains("self.pause_scheduler(mode=mode,clear_cache=clear_prefix_cache,reset_connector=reset_connector,)")
        && sleep.contains("model_executor.sleep(level)")
        && pause.contains("ifclear_cacheandnotreset_connector:")
        && pause.contains("whileself.scheduler.has_requests()orself.batch_queue:")
        && pause.contains("self.post_step(model_executed)")
        && (pause.contains("self._finish_pause(clear_cache,reset_connector)")
            || pause.contains("self._finish_pause(clear_cache,reset_connector,reset_mm_cache)"))
        && proc_pause.contains("ifself._pause_complete():")
        && (proc_pause.contains("engine._finish_pause(clear_cache,reset_connector)")
            || proc_pause
                .contains("engine._finish_pause(clear_cache,reset_connector,reset_mm_cache)"))
        && proc_pause.contains("self._idle_state_callbacks.append(")
        && method(&core, "EngineCoreProc", "_pause_complete").contains("returnnotself.has_work()")
        && method(&core, "EngineCoreProc", "has_work").contains("self.scheduler.has_requests()")
        && scheduler_requests.contains("self.connector.has_pending_push_work()")
        && scheduler_requests.contains("self.has_finished_requests()")
        && method(&scheduler, "Scheduler", "has_finished_requests").contains("len(self.requests)>(num_running+num_waiting)")
        && (finish.contains("self._reset_caches(reset_connector=reset_connector)")
            || finish.contains(
                "self._reset_caches(reset_connector=reset_connector,reset_mm_cache=reset_mm_cache)",
            ))
        && reset.contains("reset_connector=reset_connector")
        && method(&core, "EngineCore", "reset_prefix_cache")
            .contains("self.scheduler.reset_prefix_cache(reset_running_requests,reset_connector)")
        && scheduler_reset.contains("ifreset_connector:reset_successful=self.reset_connector_cache()")
}

/// ADR 0034: SGLang's recognized non-clearing reset completes pending
/// transfers and clears only local flow state. Unknown shapes stay closed.
fn sglang_preserves_lmcache(site: &Path) -> bool {
    let Ok(text) = read_source(
        &site.join("sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py"),
    ) else {
        return false;
    };
    let Some(reset) = class_body(&text, "LMCacheUnifiedRadixCache")
        .and_then(|body| block_body(body, "    def reset"))
    else {
        return false;
    };
    let reset = compact_code(reset);
    reset.contains("pending.operation.future.result(timeout=connector.operation_timeout)")
        && reset.contains("connector.complete_store(pending.operation,synchronize=False)")
        && reset.contains("connector.complete_load(flow.load,synchronize=False)")
        && reset.contains("self._pending_stores.clear()")
        && reset.contains("connector.end_all_sessions()")
        && reset.contains("super().reset()")
        && !reset.contains("connector.reset")
        && !reset.contains("connector.clear")
}

/// Whether `flag` is declared as a quoted option name.
fn declares_option(text: &str, flag: &str) -> bool {
    text.contains(&format!("\"{flag}\"")) || text.contains(&format!("'{flag}'"))
}

/// The string choices of the `add_argument(...)` call that declares `flag`
/// (its `choices=[...]` or `choices=(...)` keyword argument), read from
/// Python tokens so comments and string contents declare nothing. `None`
/// when no call or more than one declares the flag, or its choices are
/// absent or not plain string literals, or when the call is not a plain
/// statement of a function body (nested under `if`, `try`, `with`, a loop,
/// or inside an expression), since then it is not known to run.
fn option_choices(text: &str, flag: &str) -> Option<Vec<String>> {
    let (tokens, starts) = python_tokens(text);
    let mut declared = None;
    let mut at = 0;
    while at + 1 < tokens.len() {
        at += 1;
        if tokens[at - 1] != Token::Name("add_argument".into()) || tokens[at] != Token::Mark('(') {
            continue;
        }
        let mut depth = 0usize;
        let mut end = at;
        for (offset, token) in tokens[at..].iter().enumerate() {
            match token {
                Token::Mark('(' | '[' | '{') => depth += 1,
                Token::Mark(')' | ']' | '}') => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0 {
                end = at + offset;
                break;
            }
        }
        let call = &tokens[at + 1..end.max(at + 1)];
        if names_option(call, flag) {
            // Two declarations may sit on different branches: neither is known active.
            if declared.is_some() {
                return None;
            }
            // ADR 0034 amendment A6 (#464): a guarded declaration may never run.
            if !unconditional_statement(&tokens, &starts, at - 1, end) {
                return None;
            }
            declared = Some(call);
        }
    }
    call_choices(declared?)
}

/// Whether `flag` is a whole positional argument of the call, not a string
/// inside a keyword argument such as its help text.
fn names_option(call: &[Token], flag: &str) -> bool {
    let mut depth = 0usize;
    call.iter().enumerate().any(|(i, token)| {
        match token {
            Token::Mark('(' | '[' | '{') => depth += 1,
            Token::Mark(')' | ']' | '}') => depth = depth.saturating_sub(1),
            Token::Text(text) if depth == 0 && text == flag => {
                let comma = Some(&Token::Mark(','));
                return (i == 0 || call.get(i - 1) == comma)
                    && (i + 1 == call.len() || call.get(i + 1) == comma);
            }
            _ => {}
        }
        false
    })
}

/// Whether the call whose callee name is `tokens[name]` and whose closing
/// parenthesis is `tokens[close]` is a whole statement (`a.b.name(...)`)
/// whose enclosing blocks are only `def` and `class` bodies.
fn unconditional_statement(
    tokens: &[Token],
    starts: &[Option<usize>],
    name: usize,
    close: usize,
) -> bool {
    let Some(first) = (0..=name).rev().find(|&i| starts[i].is_some()) else {
        return false;
    };
    let dotted = tokens[first..name].iter().enumerate().all(|(i, token)| {
        if i.is_multiple_of(2) {
            matches!(token, Token::Name(_))
        } else {
            *token == Token::Mark('.')
        }
    });
    let ends_line = close + 1 >= tokens.len() || starts[close + 1].is_some();
    if !(name - first).is_multiple_of(2) || !dotted || !ends_line {
        return false;
    }
    let mut indent = starts[first].unwrap_or(0);
    for k in (0..first).rev() {
        let Some(outer) = starts[k] else { continue };
        if outer >= indent {
            continue;
        }
        let header = match &tokens[k] {
            Token::Name(word) if word == "async" => tokens.get(k + 1),
            token => Some(token),
        };
        if !matches!(header, Some(Token::Name(word)) if word == "def" || word == "class") {
            return false;
        }
        indent = outer;
    }
    indent == 0
}

#[derive(PartialEq, Eq)]
enum Token {
    Text(String),
    Name(String),
    Mark(char),
}

/// Python tokens, each paired with the indentation of the logical line it
/// starts, if it starts one.
fn python_tokens(text: &str) -> (Vec<Token>, Vec<Option<usize>>) {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut starts = Vec::new();
    let (mut depth, mut line_begin, mut line_start) = (0usize, 0usize, true);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let continued = c == '\\' && chars.get(i + 1) == Some(&'\n');
        if c != '#' && !c.is_whitespace() && !continued {
            starts.push(line_start.then_some(i - line_begin));
            line_start = false;
        }
        if c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '"' || c == '\'' {
            let width = if chars[i..].starts_with(&[c, c, c]) {
                3
            } else {
                1
            };
            i += width;
            let mut literal = String::new();
            while i < chars.len() && !chars[i..].starts_with(&[c; 3][..width]) {
                if chars[i] == '\\' {
                    i += 1;
                }
                literal.extend(chars.get(i));
                i += 1;
            }
            i += width;
            tokens.push(Token::Text(literal));
        } else if c.is_alphanumeric() || c == '_' {
            let from = i;
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            tokens.push(Token::Name(chars[from..i].iter().collect()));
        } else if continued {
            i += 2;
        } else {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                '\n' => {
                    line_begin = i + 1;
                    line_start |= depth == 0;
                }
                _ => {}
            }
            if !c.is_whitespace() {
                tokens.push(Token::Mark(c));
            }
            i += 1;
        }
    }
    (tokens, starts)
}

/// The `choices` keyword argument of one call's tokens: comma-separated
/// string literals, adjacent literals joined as Python joins them.
fn call_choices(call: &[Token]) -> Option<Vec<String>> {
    let mut depth = 0usize;
    let mut start = None;
    for (i, token) in call.iter().enumerate() {
        match token {
            Token::Name(name)
                if depth == 0
                    && name == "choices"
                    && call.get(i + 1) == Some(&Token::Mark('=')) =>
            {
                start = Some(i + 2);
                break;
            }
            Token::Mark('(' | '[' | '{') => depth += 1,
            Token::Mark(')' | ']' | '}') => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let start = start?;
    let close = match call.get(start)? {
        Token::Mark('(') => ')',
        Token::Mark('[') => ']',
        _ => return None,
    };
    let mut choices = Vec::new();
    let mut current: Option<String> = None;
    for (i, token) in call.iter().enumerate().skip(start + 1) {
        match token {
            Token::Text(literal) => current.get_or_insert_default().push_str(literal),
            Token::Mark(',') => choices.push(current.take()?),
            Token::Mark(mark) if *mark == close => {
                choices.extend(current.take());
                // The list must be the whole argument, not the start of an expression.
                let whole = matches!(call.get(i + 1), None | Some(Token::Mark(',')));
                return whole.then_some(choices);
            }
            _ => return None,
        }
    }
    None
}

/// A line whose statement assigns `name` (`name = ...`, `name: T = ...`).
fn assigns(text: &str, name: &str) -> bool {
    text.lines().any(|line| {
        line.trim_start().strip_prefix(name).is_some_and(|rest| {
            let rest = rest.trim_start();
            (rest.starts_with('=') && !rest.starts_with("=="))
                || (rest.starts_with(':') && rest.contains('='))
        })
    })
}

/// `text` without comments (from `#` to the end of its line) or whitespace,
/// so a call reads the same however it is wrapped.
fn compact_code(text: &str) -> String {
    text.lines()
        .flat_map(|line| line.split('#').next().unwrap_or_default().chars())
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// Whether `--no-<flag>` is accepted: declared outright, or `flag`'s own
/// `add_argument(...)` call uses `BooleanOptionalAction`.
fn accepts_negated_flag(text: &str, flag: &str) -> bool {
    let negated = format!("--no-{}", flag.trim_start_matches("--"));
    if declares_option(text, &negated) {
        return true;
    }
    ["\"", "'"].iter().any(|quote| {
        text.match_indices(&format!("{quote}{flag}{quote}"))
            .any(|(at, _)| {
                let rest = &text[at..];
                let call = rest.find("add_argument(").map_or(rest, |end| &rest[..end]);
                call.contains("BooleanOptionalAction")
            })
    })
}

fn is_identifier(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// A top-level `class <name>(` or `class <name>:`.
fn defines_class(text: &str, name: &str) -> bool {
    class_body(text, name).is_some()
}

/// The indented body of the top-level class `name`: the lines after its
/// header up to the next top-level statement.
fn class_body<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    block_body(text, &format!("class {name}"))
}

/// The body of the top-level `def name(`.
fn function_body<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    block_body(text, &format!("def {name}"))
}

/// The text after a line starting with `header` and then `(` or `:`,
/// up to the next statement at the header's indentation (excluding its
/// own continuation, comments and blanks). Also handles class methods.
fn block_body<'a>(text: &'a str, header: &str) -> Option<&'a str> {
    let mut offset = 0;
    let indent = header.len() - header.trim_start().len();
    let mut start = None;
    for line in text.split_inclusive('\n') {
        let here = offset;
        offset += line.len();
        match start {
            None => {
                if let Some(rest) = line.strip_prefix(header) {
                    if rest.starts_with('(') || rest.starts_with(':') {
                        start = Some(offset);
                    }
                }
            }
            Some(begin) => {
                let statement = line.trim_start();
                let same_level = !statement.is_empty() && line.len() - statement.len() <= indent;
                if same_level && !statement.starts_with(')') && !statement.starts_with('#') {
                    return Some(&text[begin..here]);
                }
            }
        }
    }
    start.map(|begin| &text[begin..])
}

/// A field annotation `name:` in the class body (`cache_salt: str = ""`).
fn class_declares_field(text: &str, class: &str, field: &str) -> bool {
    class_body(text, class).is_some_and(|body| {
        body.lines().any(|line| {
            line.strip_prefix("    ")
                .filter(|statement| !statement.starts_with(char::is_whitespace))
                .is_some_and(|statement| declares_field(statement, field))
        })
    })
}

/// A line whose statement is the annotation `name: ...`.
fn declares_field(text: &str, field: &str) -> bool {
    text.lines().any(|line| {
        line.trim_start()
            .strip_prefix(field)
            .is_some_and(|rest| rest.trim_start().starts_with(':'))
    })
}

/// ADR 0033 §5: 0.5.7 moves matching fields into an immutable identity.
/// A getter alone is not enough: flat construction and replacement must
/// preserve the supplied salt in the identity that ObjectKey stores.
fn identity_backed_salt(text: &str) -> bool {
    if !class_declares_field(text, "ObjectKeyIdentity", "cache_salt")
        || !class_declares_field(text, "ObjectKey", "identity")
    {
        return false;
    }
    let Some(class) = class_body(text, "ObjectKey") else {
        return false;
    };
    let getter = class.contains("    @property\n    def cache_salt(")
        && block_body(class, "    def cache_salt")
            .is_some_and(|body| compact_code(body).contains("returnself.identity.cache_salt"));
    let constructor = block_body(class, "    def __init__").is_some_and(|body| {
        let code = compact_code(body);
        call_has_argument_value(
            body,
            "ObjectKeyIdentity",
            "cache_salt",
            Some("cache_saltifcache_saltisnotNoneelse\"\""),
        ) && call_has_argument_value(
            body,
            "replace",
            "cache_salt",
            Some("cache_saltifcache_saltisnotNoneelseidentity.cache_salt"),
        ) && (code.contains("object.__setattr__(self,\"identity\",identity)")
            || code.contains("object.__setattr__(self,'identity',identity)"))
    });
    getter && constructor
}

/// A top-level `def name(`.
fn defines_function(text: &str, name: &str) -> bool {
    text.lines().any(|line| {
        line.strip_prefix(&format!("def {name}"))
            .is_some_and(|rest| rest.starts_with('('))
    })
}

/// Match a keyword's value as well when checking a salt-preserving hop.
fn call_has_argument_value(text: &str, callee: &str, argument: &str, value: Option<&str>) -> bool {
    let opener = format!("{callee}(");
    let keyword = format!("{argument}=");
    let mut from = 0;
    while let Some(found) = text[from..].find(&opener) {
        let at = from + found;
        from = at + opener.len();
        if text[..at].chars().next_back().is_some_and(is_identifier) {
            continue;
        }
        let mut depth = 1usize;
        let mut end = None;
        for (index, c) in text[from..].char_indices() {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(from + index);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            return false;
        };
        let arguments: String = text[from..end]
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let named = arguments.match_indices(&keyword).any(|(index, _)| {
            if index != 0 && !arguments[..index].ends_with(',') {
                return false;
            }
            let depth = arguments[..index].chars().fold(0usize, |depth, c| match c {
                '(' | '[' | '{' => depth + 1,
                ')' | ']' | '}' => depth.saturating_sub(1),
                _ => depth,
            });
            if depth != 0 {
                return false;
            }
            let Some(value) = value else {
                return true;
            };
            let rest = &arguments[index + keyword.len()..];
            let mut depth = 0usize;
            let end = rest
                .char_indices()
                .find_map(|(at, c)| match c {
                    '(' | '[' | '{' => {
                        depth += 1;
                        None
                    }
                    ')' | ']' | '}' => {
                        depth = depth.saturating_sub(1);
                        None
                    }
                    ',' if depth == 0 => Some(at),
                    _ => None,
                })
                .unwrap_or(rest.len());
            rest[..end].trim_matches(['(', ')']) == value
        });
        if named {
            return true;
        }
    }
    false
}

/// Every module an `import` statement of `text` imports, with its offset:
/// `import a.b` gives `a.b`; `from a.b import c, d` gives `a.b`, `a.b.c`
/// and `a.b.d` (a name may be a submodule). Parenthesized and
/// backslash-continued statements are joined.
fn import_statements(text: &str) -> Vec<(usize, Vec<String>)> {
    let mut found = Vec::new();
    let mut lines = text.split_inclusive('\n');
    let mut offset = 0;
    while let Some(line) = lines.next() {
        let at = offset;
        offset += line.len();
        let trimmed = line.trim_start();
        if !trimmed.starts_with("import ") && !trimmed.starts_with("from ") {
            continue;
        }
        let mut statement = trimmed.trim_end().to_owned();
        let open = |s: &str| s.matches('(').count() > s.matches(')').count();
        while open(&statement) || statement.ends_with('\\') {
            let Some(next) = lines.next() else { break };
            offset += next.len();
            statement = statement.trim_end_matches('\\').to_owned();
            statement.push(' ');
            statement.push_str(next.trim());
        }
        let statement = statement.split('#').next().unwrap_or_default();
        let tokens: Vec<&str> = statement
            .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ','))
            .filter(|t| !t.is_empty())
            .collect();
        let mut modules = Vec::new();
        match tokens.as_slice() {
            ["from", base, "import", names @ ..] => {
                modules.push((*base).to_owned());
                let mut names = names.iter();
                while let Some(name) = names.next() {
                    if *name == "as" {
                        names.next();
                        continue;
                    }
                    modules.push(format!("{base}.{name}"));
                }
            }
            ["import", names @ ..] => {
                let mut names = names.iter();
                while let Some(name) = names.next() {
                    if *name == "as" {
                        names.next();
                        continue;
                    }
                    modules.push((*name).to_owned());
                }
            }
            _ => {}
        }
        found.push((at, modules));
    }
    found
}

fn imported_modules(text: &str) -> Vec<String> {
    import_statements(text)
        .into_iter()
        .flat_map(|(_, modules)| modules)
        .collect()
}

/// SGLang's cache registry: under its `if ... enable_lmcache` branch, the
/// first LMCache cache module it imports is the unified radix cache.
fn selects_unified_radix_cache(text: &str) -> bool {
    const STORAGE: &str = "sglang.srt.mem_cache.storage.lmcache.";
    const UNIFIED: &str = "sglang.srt.mem_cache.storage.lmcache.lmcache_unified_radix_cache";
    let mut offset = 0;
    let mut gate = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if (trimmed.starts_with("if ") || trimmed.starts_with("elif "))
            && trimmed.contains("enable_lmcache")
        {
            gate = Some(offset);
            break;
        }
        offset += line.len();
    }
    let Some(gate) = gate else {
        return false;
    };
    import_statements(text)
        .into_iter()
        .filter(|(at, _)| *at > gate)
        .flat_map(|(_, modules)| modules)
        .find(|module| module.starts_with(STORAGE))
        .is_some_and(|module| module == UNIFIED || module.starts_with(&format!("{UNIFIED}.")))
}

/// `name = module:function` in the `[console_scripts]` section.
fn console_script(text: &str, name: &str) -> Option<(String, String)> {
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_section = line == "[console_scripts]";
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != name {
            continue;
        }
        let value = value.split('[').next().unwrap_or_default().trim();
        let (module, function) = value.split_once(':')?;
        let (module, function) = (module.trim(), function.trim());
        let valid = |s: &str| {
            !s.is_empty()
                && s.split('.')
                    .all(|part| !part.is_empty() && part.chars().all(is_identifier))
        };
        return (valid(module) && valid(function) && !function.contains('.'))
            .then(|| (module.to_owned(), function.to_owned()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lmcache_import_statements_cover_every_form() {
        let text = "import a.b as c, d\nfrom x.y import (\n    z,\n    w as v,\n)\nfrom p import \\\n    q\n";
        assert_eq!(
            imported_modules(text),
            ["a.b", "d", "x.y", "x.y.z", "x.y.w", "p", "p.q"]
        );
    }

    // T45 (ADR 0033 §5): salt values, not just keyword presence, reach
    // the direct constructor or factory; nested arguments stay separate.
    #[test]
    fn lmcache_calls_match_salt_values() {
        for callee in ["IPCCacheServerKey", "IPCCacheServerKey.from_token_ids"] {
            for (arguments, expected) in [
                ("model_name=m, cache_salt=op.cache_salt", true),
                ("model_name=f(a,b), cache_salt=(op.cache_salt)", true),
                ("model_name=m, salt=op.cache_salt", false),
                ("model_name=m, cache_salt=\"\"", false),
                ("nested=f(cache_salt=op.cache_salt), cache_salt=\"\"", false),
            ] {
                // The keyword belongs to the outer call, not a nested one.
                assert_eq!(
                    call_has_argument_value(
                        &format!("k = {callee}({arguments})"),
                        callee,
                        "cache_salt",
                        Some("op.cache_salt"),
                    ),
                    expected,
                    "{callee}: {arguments}",
                );
            }
        }
        assert!(!call_has_argument_value(
            "k = MyIPCCacheServerKey(cache_salt=op.cache_salt)",
            "IPCCacheServerKey",
            "cache_salt",
            Some("op.cache_salt"),
        ));
    }

    #[test]
    fn lmcache_class_bodies_end_at_the_next_top_level_statement() {
        let text = "class A:\n    x: int\n\n@dataclass\nclass B:\n    cache_salt: str = \"\"\n";
        assert!(!class_declares_field(text, "A", "cache_salt"));
        assert!(class_declares_field(text, "B", "cache_salt"));
        // T45: a constructor parameter is not a stored class field.
        assert!(!class_declares_field(
            "class C:\n    def __init__(\n        self,\n        cache_salt: str = \"\",\n    ):\n        pass\n",
            "C",
            "cache_salt",
        ));
    }

    #[test]
    fn lmcache_console_script_reads_its_section_only() {
        let text = "[gui_scripts]\nlmcache = other:main\n[console_scripts]\nlmcache = lmcache.cli.main:main\nlmcache_server = lmcache.v1.server.__main__:main\n";
        assert_eq!(
            console_script(text, "lmcache"),
            Some(("lmcache.cli.main".into(), "main".into()))
        );
        assert_eq!(console_script("[console_scripts]\n", "lmcache"), None);
    }
}
