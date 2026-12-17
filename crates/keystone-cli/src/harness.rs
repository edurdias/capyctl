//! SPEC §§14–15 / ADR 0052. The closed adapter set knows harness files only;
//! consent, discovery, registration, credentials and undo use one path.
mod discovery;
mod ownership;
mod transaction;
use ownership::Owner;
mod document;
mod registration;
mod storage;

use crate::{
    inference_keys::{self, Destination},
    output::{OutputFormat, StructuredError},
};
use discovery::{Models, Role};
use document::Document;
use registration::{backup, edited, merge, model_entry, provider, restore, save, Changes, Record};
use serde_json::{json, Value};
use std::{
    io::{IsTerminal, Read, Write},
    path::{Path, PathBuf},
};
use storage::{conflict, unsafe_file, Image};

type Result<T, E = StructuredError> = std::result::Result<T, E>;
fn error(code: &'static str, message: impl Into<String>) -> StructuredError {
    StructuredError {
        code,
        message: message.into(),
        retry_after_ms: None,
    }
}
/// ADR 0052 §4: emit the transport warning once, even if discovery or
/// delivery subsequently fails. JSON keeps it with the result or refusal.
#[derive(Default)]
pub struct Diagnostics {
    http: bool,
    pending_id: Option<String>,
}
impl Diagnostics {
    fn http(&mut self, format: OutputFormat) {
        if !self.http && format == OutputFormat::Text {
            eprintln!("connection is not encrypted");
        }
        self.http = true;
    }
    pub fn annotate(&self, value: &mut Value) {
        if self.http {
            value["warnings"] = json!(["connection is not encrypted"]);
        }
        if let Some(id) = &self.pending_id {
            value["revocation"] = "pending".into();
            value["key_id"] = id.clone().into();
        }
    }
    pub fn print_error(&self, err: &StructuredError, format: OutputFormat) {
        if format == OutputFormat::Json {
            let mut v = json!({"code":err.closed_code(),"message":err.message});
            if let Some(ms) = err.retry_after_ms {
                v["retry_after_ms"] = ms.into();
            }
            self.annotate(&mut v);
            eprintln!("{v}");
        } else {
            crate::output::print_error(err, format);
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Adapter {
    Pi,
    Omp,
    OpenCode,
}
impl Adapter {
    pub fn name(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Omp => "omp",
            Self::OpenCode => "opencode",
        }
    }
    fn provider_key(self) -> &'static str {
        match self {
            Self::Pi | Self::Omp => "providers",
            Self::OpenCode => "provider",
        }
    }
    fn provider_pointer(self) -> &'static str {
        match self {
            Self::Pi | Self::Omp => "/providers/keystone",
            Self::OpenCode => "/provider/keystone",
        }
    }
    fn provider_field(self) -> &'static str {
        match self {
            Self::Pi | Self::Omp => "providers.keystone",
            Self::OpenCode => "provider.keystone",
        }
    }
    fn single_file(self) -> bool {
        self == Self::OpenCode
    }
    // Upstream provider files, credential commands, model IDs and defaults:
    // https://github.com/badlogic/pi-mono/blob/main/packages/coding-agent/docs/models.md
    // https://github.com/badlogic/pi-mono/blob/main/packages/coding-agent/docs/settings.md
    // https://github.com/can1357/oh-my-pi/blob/main/docs/models.md
    // https://github.com/can1357/oh-my-pi/blob/main/packages/utils/src/dirs.ts
    // https://opencode.ai/docs/config
    fn files(self, dir: &Path) -> Result<(PathBuf, PathBuf)> {
        Ok(match self {
            Self::Pi => (dir.join("models.json"), dir.join("settings.json")),
            Self::Omp => {
                let mut p = dir.join("models.yml");
                if !storage::present(&p)? {
                    let alt = dir.join("models.yaml");
                    if storage::present(&alt)? {
                        p = alt;
                    } else if storage::present(&dir.join("models.json"))? {
                        return Err(error("unsupported","Let omp migrate its legacy models.json before configuring this provider."));
                    }
                }
                let mut settings = dir.join("config.yml");
                if !storage::present(&settings)? && storage::present(&dir.join("config.yaml"))? {
                    settings = dir.join("config.yaml");
                }
                (p, settings)
            }
            Self::OpenCode => {
                if storage::present(&dir.join("opencode.jsonc"))? {
                    return Err(error(
                        "unsupported",
                        "Convert opencode.jsonc to opencode.json before configuring this provider.",
                    ));
                }
                let config = dir.join("opencode.json");
                (config.clone(), config)
            }
        })
    }
    fn defaults(self, model: &str) -> Vec<(&'static [&'static str], Value)> {
        match self {
            Self::Pi => vec![
                (&["defaultProvider"], json!("keystone")),
                (&["defaultModel"], json!(model)),
            ],
            Self::Omp => vec![(
                &["modelRoles", "default"],
                json!(format!("keystone/{model}")),
            )],
            Self::OpenCode => vec![(&["model"], json!(format!("keystone/{model}")))],
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, clap::Args)]
#[command(group(clap::ArgGroup::new("harness_operation").args(["refresh","status","remove"])))]
pub struct Options {
    /// Replace the registered chat model list with today's visible routes.
    #[arg(long)]
    refresh: bool,
    /// Inspect this user's configuration without contacting a role.
    #[arg(long, conflicts_with_all=["dry_run","yes","force","endpoint","make_default","key_id"])]
    status: bool,
    /// Undo this registration and revoke its named key when authorized.
    #[arg(long, conflicts_with_all=["make_default","key_id","endpoint"])]
    remove: bool,
    /// Preview the operation without writing files or creating a key.
    #[arg(long)]
    dry_run: bool,
    /// Accept the proposed change without a terminal prompt.
    #[arg(long)]
    yes: bool,
    /// Back up the whole file before replacing a conflicting provider.
    #[arg(long)]
    force: bool,
    /// Use this harness configuration directory (including an omp profile).
    #[arg(long, value_name = "DIR")]
    harness_dir: Option<PathBuf>,
    /// Use an explicitly delivered inference credential, not a local administrator.
    #[arg(long, value_name = "URL", requires = "key_id")]
    endpoint: Option<String>,
    /// Stable ID of the named key delivered by the role owner.
    #[arg(long,value_name="ID", requires_all=["endpoint","key_source"])]
    key_id: Option<String>,
    /// Read the inference key from a private file in an owner-only directory.
    #[arg(long, value_name = "FILE", group = "key_source", requires = "key_id")]
    key_file: Option<PathBuf>,
    /// Read the inference key from a pipe; never put it on the command line.
    #[arg(long, group = "key_source", requires = "key_id")]
    key_stdin: bool,
    /// Set the default to this exact chat route. Otherwise leave it unchanged.
    #[arg(long, value_name = "MODEL")]
    make_default: Option<String>,
    /// Confirm the role owner revoked the pending key by its stable ID.
    #[arg(long, requires = "remove")]
    revocation_confirmed: bool,
}
fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}
fn secret(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes)
        .ok()
        .map(|s| s.trim_end_matches(['\r', '\n']))
        .filter(|s| (1..=4096).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_graphic()))
        .ok_or_else(|| {
            error(
                "invalid_config",
                "Expected a private file or pipe containing one inference key.",
            )
        })
}
fn consent(opts: &Options, plan: &Value, format: OutputFormat) -> Result<()> {
    if opts.yes {
        return Ok(());
    }
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Err(error(
            "not_interactive",
            "Review --dry-run and pass --yes to apply the change.",
        ));
    }
    if format == OutputFormat::Json {
        eprintln!("{plan}");
    } else {
        eprint!("{}", render(plan));
    }
    eprint!("Apply this change? [y/N] ");
    std::io::stderr()
        .flush()
        .map_err(|_| error("internal", "Could not show confirmation."))?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|_| error("declined", "Nothing changed."))?;
    if !matches!(line.trim().to_ascii_lowercase().as_str(), "yes" | "y") {
        return Err(error("declined", "Nothing changed."));
    }
    Ok(())
}
fn missing() -> StructuredError {
    error(
        "harness_not_configured",
        "No registration. Run harness set-up first.",
    )
}
fn pending(id: &str) -> StructuredError {
    error("harness_revocation_pending",format!("Revocation is pending for {id}. Revoke this ID on its original role, then run --remove --revocation-confirmed."))
}
fn encode(v: &impl serde::Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(v)
        .map_err(|_| error("internal", "Could not encode the registration."))
}
fn record(image: &Image) -> Option<Record> {
    serde_json::from_slice::<Record>(image.bytes.as_deref()?)
        .ok()
        .filter(Record::valid)
}
fn operation(opts: &Options) -> &'static str {
    if opts.remove {
        "remove"
    } else if opts.refresh {
        "refresh"
    } else if opts.status {
        "status"
    } else {
        "configure"
    }
}

pub async fn execute(
    adapter: Adapter,
    opts: &Options,
    role_state: &Path,
    config: Option<&Path>,
    format: OutputFormat,
    diagnostics: &mut Diagnostics,
) -> Result<Value> {
    if nix::unistd::geteuid().is_root() {
        return Err(error("invalid_config","Run this command as the harness user, not root. Have the role owner deliver a named key if needed."));
    }
    let home = env_path("HOME")
        .ok_or_else(|| error("invalid_config", "Set HOME to your home directory."))?;
    let state = env_path("XDG_CONFIG_HOME")
        .unwrap_or_else(|| home.join(".config"))
        .join("keystone/harnesses")
        .join(adapter.name());
    let mut report = json!({"api_version":"1","harness":adapter.name(),"operation":operation(opts),"warnings":[],"configured":false,"dry_run":opts.dry_run});
    let journal = transaction::manifest(&state)?;
    if journal.bytes.is_some() {
        report["transaction"] = "interrupted".into();
        if opts.status || opts.dry_run {
            return Ok(report);
        }
        consent(opts, &report, format)?;
        let _lock = storage::lock(&state)?;
        journal.check()?;
        transaction::recover(&state)?;
        report["transaction"] = "recovered".into();
    }
    let registration = Image::read(&state.join("registration.json"), true)?;
    let pending_file = Image::read(&state.join("pending.json"), true)?;
    let owner_file = Owner::file(&state)?;
    let owner = Owner::read(&owner_file)?;
    let old = record(&registration).filter(|r| {
        owner.as_ref().is_none_or(|o| {
            r.registration == o.registration && r.key_id == o.key_id && r.store_id == o.store_id
        })
    });
    let corrupt = registration.bytes.is_some() && old.is_none();
    let orphan = owner.as_ref().filter(|_| old.is_none());
    if let Some(o) = orphan {
        report["key_name"] = json!(o.name(adapter));
        report["key_id"] = json!(o.key_id);
        report["revocation"] = "pending".into();
        if corrupt {
            report["conflict"] = true.into();
            report["registration_state"] = "corrupt".into();
            report["registration_file"] = json!(registration.path);
            if opts.remove {
                let location = o
                    .provider_file
                    .as_ref()
                    .map(|file| file.display().to_string())
                    .unwrap_or_else(|| format!("the {} provider configuration", adapter.name()));
                let key = state.join(format!("key-{}", o.registration));
                report["manual_cleanup"]=json!(format!("The provider file and corrupt registration record are not changed. In {location}, remove {} if its apiKey refers to {}. Reset any default that selects that provider. The previous default cannot be recovered from this record.", adapter.provider_field(), key.display()));
                report["configured"] = Value::Null;
            }
        }
        if opts.status {
            return Ok(report);
        }
        if corrupt && !opts.force && !opts.revocation_confirmed {
            return Err(conflict(&registration.path, "registration record"));
        }
        if opts.remove {
            if opts.dry_run {
                return Ok(report);
            }
            consent(opts, &report, format)?;
            let _lock = storage::lock(&state)?;
            registration.check()?;
            owner_file.check()?;
            pending_file.check()?;
            if !opts.revocation_confirmed {
                let role = if o.store_id.is_some() {
                    diagnostics.http(format);
                    Role::resolve(role_state, config).await.ok()
                } else {
                    None
                };
                if let Err(e) = o.revoke(role.as_ref(), adapter).await {
                    diagnostics.pending_id.clone_from(&o.key_id);
                    return Err(e);
                }
            }
            o.discard(&state)?;
            pending_file.replace(None, 0o600)?;
            report["revocation"] = if opts.revocation_confirmed {
                "owner_confirmed"
            } else {
                "revoked"
            }
            .into();
            return Ok(report);
        }
        if !corrupt {
            diagnostics.pending_id.clone_from(&o.key_id);
            return Err(error("harness_revocation_pending",format!("Interrupted key delivery for {}. Run --remove to recover before configuring another key.", o.name(adapter))));
        }
        report["old_key_id"] = json!(o.key_id);
    }
    if let Some(bytes) = &pending_file.bytes {
        let id: String =
            serde_json::from_slice(bytes).map_err(|_| unsafe_file(&pending_file.path))?;
        if !keystone_store::inference_keys::valid_id(&id) {
            return Err(unsafe_file(&pending_file.path));
        }
        report["key_id"] = json!(id);
        report["revocation"] = json!("pending");
        if opts.status {
            return Ok(report);
        }
        if !opts.revocation_confirmed {
            diagnostics.pending_id = Some(id.clone());
            return Err(pending(&id));
        }
        if !opts.dry_run {
            consent(opts, &report, format)?;
            let _lock = storage::lock(&state)?;
            pending_file.replace(None, 0o600)?;
            report["revocation"] = json!("owner_confirmed");
        }
        return Ok(report);
    }
    if opts.revocation_confirmed {
        return Err(error(
            "invalid_config",
            "There is no pending revocation to confirm.",
        ));
    }
    if corrupt && opts.status {
        report["conflict"] = true.into();
        report["registration_file"] = json!(registration.path);
        report["registration_state"] = "corrupt".into();
        return Ok(report);
    }
    if corrupt && (!opts.force || opts.remove || opts.refresh) {
        return Err(conflict(&registration.path, "registration record"));
    }
    if adapter == Adapter::Omp
        && opts.harness_dir.is_none()
        && old.is_none()
        && std::env::var_os("OMP_PROFILE")
            .or_else(|| std::env::var_os("PI_PROFILE"))
            .is_some_and(|p| !matches!(p.to_string_lossy().trim(), "" | "default"))
    {
        return Err(error(
            "invalid_config",
            "A named omp profile is active. Pass its agent directory with --harness-dir.",
        ));
    }
    let expand_home = |p: PathBuf| match p.strip_prefix("~") {
        Ok(tail) => home.join(tail),
        Err(_) => p,
    };
    let dir = opts
        .harness_dir
        .clone()
        .map(|d| crate::engine::absolute(&d))
        .or_else(|| old.as_ref().map(|r| r.dir.clone()))
        .or_else(|| match adapter {
            Adapter::Pi | Adapter::Omp => env_path("PI_CODING_AGENT_DIR").map(expand_home),
            Adapter::OpenCode => env_path("OPENCODE_CONFIG_DIR").map(expand_home),
        })
        .unwrap_or_else(|| match adapter {
            Adapter::Pi => home.join(".pi").join("agent"),
            Adapter::Omp => {
                let name = env_path("PI_CONFIG_DIR").unwrap_or_else(|| ".omp".into());
                home.join(name.strip_prefix("/").unwrap_or(&name))
                    .join("agent")
            }
            Adapter::OpenCode => env_path("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home.join(".config"))
                .join("opencode"),
        });
    if old.as_ref().is_some_and(|r| r.dir != dir) {
        return Err(conflict(
            &dir,
            "registered harness directory; remove the previous registration first",
        ));
    }
    let (mut models_path, mut settings_path) = adapter.files(&dir)?;
    if adapter == Adapter::Omp
        && opts.make_default.is_some()
        && !storage::present(&settings_path)?
        && (storage::present(&dir.join("settings.json"))?
            || storage::present(&dir.join("agent.db"))?)
    {
        return Err(error(
            "unsupported",
            "Start omp once to migrate legacy settings, or omit --make-default. If migration leaves no settings, create an empty config.yml before trying again.",
        ));
    }
    if let Some(r) = &old {
        let registered = dir.join(&r.model_file);
        // Never force an edit of a different file when omp's file precedence
        // changed since registration. Remove always targets the recorded files.
        if registered != models_path && !opts.remove {
            return Err(conflict(
                &models_path,
                "active provider file changed; remove the old registration first",
            ));
        }
        models_path = registered;
        if r.default.is_some() {
            let registered = dir.join(&r.settings_file);
            if opts.make_default.is_some() && registered != settings_path {
                return Err(conflict(&settings_path, "active settings file changed"));
            }
            settings_path = registered;
        }
    }
    let yaml = adapter == Adapter::Omp;
    let mut doc = Document::read(&models_path, yaml)?;
    let current = doc.value.pointer(adapter.provider_pointer());
    let dirty = edited(adapter, current, old.as_ref().map(|r| &r.provider));
    report["file"] = json!(models_path);
    report["configured"] = json!(old.is_some() && current.is_some());
    report["conflict"] = json!(dirty);
    report["registration_file"] = json!(registration.path);
    if let Some(r) = &old {
        report["key_id"] = json!(r.key_id);
        report["endpoint"] = json!(r.endpoint);
    }
    if opts.status {
        return Ok(report);
    }
    if dirty && !opts.force {
        return Err(conflict(&models_path, adapter.provider_field()));
    }
    if (opts.remove || opts.refresh) && old.is_none() {
        return Err(missing());
    }
    if opts.remove {
        return remove(
            adapter,
            opts,
            old.unwrap(),
            doc,
            &settings_path,
            &state,
            registration,
            pending_file,
            role_state,
            config,
            report,
            format,
            diagnostics,
        )
        .await;
    }
    if adapter == Adapter::Pi
        && Image::read(&dir.join("auth.json"), false)?
            .bytes
            .as_deref()
            .map(serde_json::from_slice::<Value>)
            .transpose()
            .map_err(|_| unsafe_file(&dir.join("auth.json")))?
            .is_some_and(|a| a.get("keystone").is_some())
    {
        return Err(conflict(
            &dir.join("auth.json"),
            "keystone credential takes precedence; remove it in Pi",
        ));
    }
    if opts
        .key_id
        .as_deref()
        .is_some_and(|id| !keystone_store::inference_keys::valid_id(id))
    {
        return Err(error(
            "invalid_config",
            "Expected a stable named inference key ID.",
        ));
    }
    let remote = opts.endpoint.is_some() || old.as_ref().is_some_and(|r| r.store_id.is_none());
    let role = if remote {
        None
    } else {
        diagnostics.http(format);
        Some(Role::resolve(role_state, config).await?)
    };
    let endpoint = if let Some(e) = &opts.endpoint {
        discovery::endpoint(e)?
    } else if let Some(r) = &role {
        r.endpoint.clone()
    } else {
        old.as_ref().unwrap().endpoint.clone()
    };
    let store_id = role.as_ref().map(|r| r.store_id.clone());
    if old.as_ref().is_some_and(|r| {
        r.store_id != store_id
            || remote && r.endpoint != endpoint
            || opts
                .key_id
                .as_ref()
                .is_some_and(|id| Some(id) != r.key_id.as_ref())
    }) {
        return Err(conflict(
            &registration.path,
            "role identity or key; remove this registration before changing roles",
        ));
    }
    let fresh = old.is_none();
    let mut r = old.unwrap_or_else(|| {
        Record::fresh(
            dir,
            &models_path,
            &settings_path,
            endpoint.clone(),
            store_id,
        )
    });
    r.endpoint = endpoint.clone();
    let create_key = fresh && role.as_ref().is_some_and(|r| r.keyed);
    if !fresh
        && role
            .as_ref()
            .is_some_and(|role| role.keyed != r.key_id.is_some())
    {
        return Err(conflict(
            &registration.path,
            "role authentication changed; remove and configure again",
        ));
    }
    let key_path = r.key_path(&state);
    if remote || create_key || r.key_id.is_some() {
        report["key_file"] = json!(key_path);
    }
    let name = format!("{}-{}", adapter.name(), &r.registration[26..]);
    report["endpoint"] = json!(endpoint);
    if !remote && (create_key || r.key_id.is_some()) {
        report["key_name"] = json!(name);
    }
    report["key_id"] = json!(r.key_id.as_ref().or(opts.key_id.as_ref()));
    report["key_action"] = json!(if create_key {
        "create"
    } else if fresh && remote {
        "deliver"
    } else if r.key_id.is_some() {
        "reuse"
    } else {
        "none"
    });
    if endpoint.starts_with("http://") {
        diagnostics.http(format);
    }
    let mut input = None;
    if let Some(path) = &opts.key_file {
        input = Image::read(&crate::engine::absolute(path), true)?.bytes;
        if input.is_none() {
            return Err(unsafe_file(path));
        }
    } else if opts.key_stdin {
        if std::io::stdin().is_terminal() {
            return Err(error(
                "invalid_config",
                "Pipe the key privately; do not type it on a terminal.",
            ));
        }
        let mut b = Vec::new();
        std::io::stdin()
            .take(4099)
            .read_to_end(&mut b)
            .map_err(|_| {
                error(
                    "invalid_config",
                    "Could not read the key from standard input.",
                )
            })?;
        if b.len() > 4098 {
            return Err(error(
                "invalid_config",
                "The key input exceeds its size limit.",
            ));
        }
        input = Some(b);
    } else if r.key_id.is_some() {
        input = Some(
            Image::read(&key_path, true)?
                .bytes
                .ok_or_else(|| conflict(&key_path, "registered key is missing"))?,
        );
    }
    let supplied = input.as_deref().map(secret).transpose()?;
    if !fresh && opts.key_id.is_some() {
        return Err(error(
            "invalid_config",
            "This registration already has a key; refresh without credential options.",
        ));
    }
    let apply_defaults =
        |target: &mut Document, target_path: &Path, r: &mut Record, model: &str| -> Result<()> {
            for (path, v) in adapter.defaults(model) {
                let ptr = format!("/{}", path.join("/"));
                let now = target.value.pointer(&ptr);
                if let Some(last) = &r.default {
                    if adapter
                        .defaults(last)
                        .iter()
                        .find(|(p, _)| *p == path)
                        .is_some_and(|(_, x)| Some(x) != now)
                    {
                        return Err(conflict(target_path, &ptr));
                    }
                }
                r.previous.entry(ptr).or_insert_with(|| now.cloned());
                target.set(path, Some(&v))?;
            }
            Ok(())
        };
    let settings = if let Some(model) = &opts.make_default {
        report["settings"] = json!(settings_path);
        report["default_model"] = json!(model);
        if adapter.single_file() {
            apply_defaults(&mut doc, &models_path, &mut r, model)?;
            None
        } else {
            let mut settings_doc = Document::read(&settings_path, yaml)?;
            apply_defaults(&mut settings_doc, &settings_path, &mut r, model)?;
            Some(settings_doc)
        }
    } else {
        None
    };
    let check_default = |models: &Models| -> Result<()> {
        if opts
            .make_default
            .as_ref()
            .is_some_and(|id| !models.entries.iter().any(|m| m["id"] == id.as_str()))
        {
            return Err(error(
                "invalid_config",
                "The requested default is not a visible chat route.",
            ));
        }
        Ok(())
    };
    let mut discovered = if create_key {
        None
    } else {
        Some(discovery::models(&endpoint, supplied, role.as_ref().map(|r| &r.snapshot)).await?)
    };
    if let Some(m) = &discovered {
        check_default(m)?;
        describe_models(adapter, &mut report, &r, m);
    } else {
        report["discovery"] = json!("The new key's chat routes will be read after confirmation.");
    }
    if opts.dry_run {
        return Ok(report);
    }
    consent(opts, &report, format)?;
    let _lock = storage::lock(&state)?;
    registration.check()?;
    pending_file.check()?;
    doc.file.check()?;
    if let Some(doc) = &settings {
        doc.file.check()?;
    }
    owner_file.check()?;
    if let Some(o) = orphan {
        if let Err(e) = o.revoke(role.as_ref(), adapter).await {
            diagnostics.pending_id.clone_from(&o.key_id);
            return Err(e);
        }
        o.discard(&state)?;
    }
    let mut issuing = Owner {
        registration: r.registration.clone(),
        store_id: r.store_id.clone(),
        key_id: opts.key_id.clone(),
        provider_file: Some(models_path.clone()),
    };
    if fresh && (create_key || remote) {
        issuing.write(&Owner::file(&state)?)?;
    }
    let delivery_error = || {
        error("inference_key_delivery",format!("Could not deliver the key to {}. Check free space and the private directory's ownership and permissions.",key_path.display()))
    };
    let mut created = None;
    let mut persisted_key = false;
    let mut possibly_issued = false;
    let apply = async {
        let mut dest = None;
        if create_key {
            let api = &role.as_ref().unwrap().api;
            let reply = api
                .request_tracked(
                    reqwest::Method::POST,
                    inference_keys::ROOT,
                    Some(json!({"name":name})),
                    &mut possibly_issued,
                )
                .await?;
            let id = reply["key"]["id"]
                .as_str()
                .filter(|id| keystone_store::inference_keys::valid_id(id))
                .ok_or_else(|| {
                    error(
                        "internal",
                        "Key creation returned no stable ID; check inference keys list.",
                    )
                })?;
            created = Some(id.to_owned());
            issuing.key_id.clone_from(&created);
            issuing.write(&Owner::file(&state)?)?;
            r.key_id = created.clone();
            let key = secret(reply["secret"].as_str().unwrap_or_default().as_bytes())?;
            let mut d = Destination::create(&key_path).map_err(|_| delivery_error())?;
            d.write(key).map_err(|_| delivery_error())?;
            dest = Some(d);
            discovered = Some(
                discovery::models(&endpoint, Some(key), role.as_ref().map(|r| &r.snapshot)).await?,
            );
        } else if fresh && remote {
            let mut d = Destination::create(&key_path).map_err(|_| delivery_error())?;
            d.write(supplied.ok_or_else(|| {
                error(
                    "invalid_config",
                    "A remote endpoint needs a private named key.",
                )
            })?)
            .map_err(|_| delivery_error())?;
            dest = Some(d);
            r.key_id = opts.key_id.clone();
        }
        let m = discovered.unwrap();
        check_default(&m)?;
        describe_models(adapter, &mut report, &r, &m);
        let mut planned = provider(adapter, &r, &state, m.entries)?;
        let merged = merge(
            adapter,
            doc.value.pointer(adapter.provider_pointer()),
            &r.provider,
            &mut planned,
        );
        r.provider = planned;
        doc.set(&[adapter.provider_key(), "keystone"], Some(&merged))?;
        if adapter.single_file() && opts.make_default.is_some() {
            r.default.clone_from(&opts.make_default);
            r.settings_file = r.model_file.clone();
        }
        let mut changes = Changes::default();
        if corrupt {
            backup(&registration, &state, &mut r.backups, &mut changes)?;
        }
        save(
            doc,
            &mut r.models,
            &state,
            &mut r.backups,
            dirty,
            &mut changes,
        )?;
        if let Some(settings) = settings {
            r.default.clone_from(&opts.make_default);
            r.settings_file = settings_path.file_name().unwrap().to_str().unwrap().into();
            save(
                settings,
                &mut r.settings,
                &state,
                &mut r.backups,
                false,
                &mut changes,
            )?;
        }
        changes.push(registration, Some(encode(&r)?), 0o600);
        if let Some(d) = dest {
            persisted_key = true;
            d.persist();
        }
        changes.apply(&state)?;
        Ok(())
    }
    .await;
    if let Err(e) = apply {
        // If a post-commit sync or cleanup failed, the journal decides
        // whether to finish or undo. Do not revoke a committed registration.
        if transaction::manifest(&state)?.bytes.is_some() {
            return Err(e);
        }
        if let Some(id) = &created {
            if !revoke_confirmed(&role.as_ref().unwrap().api, id).await {
                if persisted_key {
                    issuing.discard_key(&state)?;
                }
                diagnostics.pending_id = Some(id.clone());
                if pending_file.replace(Some(&encode(id)?), 0o600).is_err() {
                    return Err(error(
                        "harness_revocation_pending",
                        format!(
                            "Could not save the pending record. Revoke {id} on its original role."
                        ),
                    ));
                }
                return Err(pending(id));
            }
        }
        if fresh && (created.is_some() || remote || create_key && !possibly_issued) {
            if persisted_key {
                issuing.discard_key(&state)?;
            }
            Owner::file(&state)?.replace(None, 0o600)?;
        }
        return Err(e);
    }
    report["configured"] = true.into();
    report["key_id"] = json!(r.key_id);
    report["backups"] = json!(r.backups.iter().map(|n| state.join(n)).collect::<Vec<_>>());
    Ok(report)
}
fn describe_models(adapter: Adapter, report: &mut Value, r: &Record, m: &Models) {
    let old: std::collections::BTreeMap<String, &Value> = if adapter == Adapter::OpenCode {
        r.provider["models"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(id, v)| (id.clone(), v))
            .collect()
    } else {
        r.provider["models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| Some((m["id"].as_str()?.to_owned(), m)))
            .collect()
    };
    let new: std::collections::BTreeMap<String, Value> = m
        .entries
        .iter()
        .map(|entry| {
            (
                entry["id"].as_str().unwrap().to_owned(),
                model_entry(adapter, entry),
            )
        })
        .collect();
    report["models"] = json!(m.info);
    report["added"] = json!(new
        .keys()
        .filter(|id| !old.contains_key(*id))
        .collect::<Vec<_>>());
    report["removed"] = json!(old
        .keys()
        .filter(|id| !new.contains_key(*id))
        .collect::<Vec<_>>());
    report["changed"] = json!(new
        .iter()
        .filter(|(k, v)| old.get(*k).is_some_and(|o| *o != *v))
        .map(|(k, _)| k)
        .collect::<Vec<_>>());
}
async fn revoke_confirmed(api: &crate::client::RoleClient, id: &str) -> bool {
    match inference_keys::revoke(api, id).await {
        Ok(v) => v["revoked"] == true && v["key"]["id"] == id,
        Err(e) => e.code == "inference_key_not_found",
    }
}
#[allow(clippy::too_many_arguments)]
async fn remove(
    adapter: Adapter,
    opts: &Options,
    mut r: Record,
    mut doc: Document,
    settings_path: &Path,
    state: &Path,
    registration: Image,
    pending_file: Image,
    role_state: &Path,
    config: Option<&Path>,
    mut report: Value,
    format: OutputFormat,
    diagnostics: &mut Diagnostics,
) -> Result<Value> {
    let mut changes = Changes::default();
    if opts.force && report["conflict"] == true {
        backup(&doc.file, state, &mut r.backups, &mut changes)?;
    }
    doc.set(&[adapter.provider_key(), "keystone"], None)?;
    let mut exact = true;
    if adapter.single_file() {
        if let Some(model) = &r.default {
            let defaults = adapter.defaults(model);
            if defaults
                .iter()
                .all(|(path, v)| doc.value.pointer(&format!("/{}", path.join("/"))) == Some(v))
            {
                for (path, _) in defaults {
                    let ptr = format!("/{}", path.join("/"));
                    doc.set(path, r.previous.get(&ptr).and_then(Option::as_ref))?;
                }
            } else {
                exact = false;
            }
        }
        exact &= restore(doc, &r.models, state, &mut changes)?;
    } else {
        exact = restore(doc, &r.models, state, &mut changes)?;
        if let Some(model) = &r.default {
            let mut settings = Document::read(settings_path, adapter == Adapter::Omp)?;
            let defaults = adapter.defaults(model);
            if defaults
                .iter()
                .all(|(path, v)| settings.value.pointer(&format!("/{}", path.join("/"))) == Some(v))
            {
                for (path, _) in defaults {
                    let ptr = format!("/{}", path.join("/"));
                    settings.set(path, r.previous.get(&ptr).and_then(Option::as_ref))?;
                }
                exact &= restore(settings, &r.settings, state, &mut changes)?;
            } else {
                exact = false;
            }
        }
    }
    let key = r.key_id.as_deref();
    report["key_id"] = json!(key);
    report["revocation"] = json!(if key.is_none() {
        "none"
    } else if r.store_id.is_some() {
        "revoke"
    } else {
        "pending"
    });
    if opts.dry_run {
        return Ok(report);
    }
    consent(opts, &report, format)?;
    let _lock = storage::lock(state)?;
    registration.check()?;
    pending_file.check()?;
    // Commit the local inverse and a non-secret revocation obligation first.
    // Never revoke and then discover an unsafe key or stale backup.
    let mut key_file = None;
    if let Some(id) = key {
        key_file = Some(Image::read_for_unlink(&r.key_path(state))?);
        changes.push(pending_file, Some(encode(&id)?), 0o600);
    }
    if exact {
        for n in &r.backups {
            changes.push(Image::read(&state.join(n), true)?, None, 0o600);
        }
    } else {
        report["backups"] = json!(r.backups.iter().map(|n| state.join(n)).collect::<Vec<_>>());
    }
    changes.push(registration, None, 0o600);
    changes.apply(state)?;
    if let Some(key_file) = key_file {
        key_file.replace(None, 0o600)?;
    }
    report["configured"] = false.into();
    if let Some(id) = key {
        let role = if r.store_id.is_some() {
            diagnostics.http(format);
            Role::resolve(role_state, config).await.ok()
        } else {
            None
        };
        let o = Owner {
            registration: r.registration,
            store_id: r.store_id,
            key_id: Some(id.into()),
            provider_file: None,
        };
        if o.revoke(role.as_ref(), adapter).await.is_err() {
            diagnostics.pending_id = Some(id.into());
            return Err(pending(id));
        }
        o.discard(state)?;
        Image::read(&state.join("pending.json"), true)?.replace(None, 0o600)?;
        report["revocation"] = json!("revoked");
    }
    Ok(report)
}
pub fn render(v: &Value) -> String {
    let mut out = format!(
        "{}: {}{}\n",
        v["harness"].as_str().unwrap_or_default(),
        v["operation"].as_str().unwrap_or_default(),
        if v["dry_run"] == true {
            " (preview)"
        } else {
            ""
        }
    );
    for k in [
        "file",
        "settings",
        "endpoint",
        "key_action",
        "key_name",
        "key_id",
        "revocation",
        "discovery",
        "default_model",
        "registration_file",
        "registration_state",
        "transaction",
        "old_key_id",
        "key_file",
        "manual_cleanup",
    ] {
        if let Some(s) = v[k].as_str() {
            out.push_str(&format!("{k}: {s}\n"));
        }
    }
    for k in ["configured", "conflict"] {
        if let Some(b) = v[k].as_bool() {
            out.push_str(&format!("{k}: {b}\n"));
        }
    }
    for m in v["models"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  {} — {}{}\n",
            m["id"].as_str().unwrap_or_default(),
            m["context_window"].as_u64().map_or_else(
                || "harness context default".into(),
                |n| format!("context {n}, client budget {}", m["client_budget"])
            ),
            m["state"].as_str().map_or_else(String::new, |s| format!(
                ", {s}, activation {}",
                m["activation"].as_str().unwrap_or("unknown")
            ))
        ));
    }
    for k in ["added", "removed", "changed", "backups"] {
        for s in v[k]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            out.push_str(&format!("{k}: {s}\n"));
        }
    }
    crate::output::terminal_text(out).into_owned()
}
