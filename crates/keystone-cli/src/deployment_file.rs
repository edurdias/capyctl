//! The deployment file the CLI reads (`keystone deploy model --file`,
//! `keystone validate config`).
//!
//! Owner decision 2026-09-25 (ADR 0014 amendment "minimal deployment file"):
//! `name`, `engine` and `model` are a deployment, and keystone completes the rest
//! (`keystone_config::deployment_defaults`, inside the strict parse). Two things
//! only the machine the file is written on can do happen here, before the
//! document leaves it:
//!
//! - a model path starting with `~/` is expanded against this user's home
//!   directory, as a shell would;
//! - `deploy model` pins a `hf: owner/repo[@branch-or-tag]` shorthand to the
//!   commit it names now, asking the Hugging Face API at the endpoint named
//!   by `--hf-endpoint`, else `KEYSTONE_HF_ENDPOINT`, else the Hugging Face
//!   tools' `HF_ENDPOINT`, else the role document's
//!   `model_sources.huggingface_endpoint` (owner rule 2026-09-25: every
//!   setting three ways), else `https://huggingface.co`, so the server only
//!   ever stores a pinned source (ADR 0008). `validate config` never
//!   contacts the network, so it refuses an unpinned reference with the way to
//!   pin it.

use std::path::{Path, PathBuf};

use keystone_config::deployment_defaults::expand_home;
use keystone_config::deployment_pin::{self, hub_endpoint, Hub, CLI_TOKEN_HINT};
use keystone_config::model_source::DEFAULT_HUGGINGFACE_ENDPOINT;
use serde_json::Value;

use crate::output::StructuredError;

/// The Hugging Face endpoint variable (the one the Hugging Face tools read).
pub const HF_ENDPOINT_ENV: &str = keystone_config::model_settings::HF_TOOLS_ENDPOINT_ENV;
/// Bound on a deployment file read.
const MAX_BYTES: usize = 1024 * 1024;

fn invalid(message: impl Into<String>) -> StructuredError {
    StructuredError {
        code: "invalid_config",
        message: message.into(),
        retry_after_ms: None,
    }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Read a deployment file, bounded.
pub fn read_text(file: &Path) -> Result<String, StructuredError> {
    use std::io::Read;
    let source = std::fs::File::open(file).map_err(|_| invalid("Cannot read deployment file"))?;
    let mut contents = String::new();
    source
        .take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut contents)
        .map_err(|_| invalid("Cannot read deployment file"))?;
    if contents.len() > MAX_BYTES {
        return Err(invalid("Deployment file is too large"));
    }
    Ok(contents)
}

/// `text` with a `~/` model path expanded against this user's home, as JSON
/// (which is YAML); `text` itself when there is nothing to expand or it does
/// not parse (the strict parse then reports why).
pub fn with_home_expanded(text: &str) -> String {
    let Ok(mut document) = keystone_config::parse_document(text) else {
        return text.to_owned();
    };
    let before = document.clone();
    expand_home(&mut document, home().as_deref());
    if document == before {
        text.to_owned()
    } else {
        serde_json::to_string(&document).expect("a parsed document serializes")
    }
}

/// The deployment document `deploy model --file` sends: the file with a `~/`
/// model path expanded and each Hugging Face reference (the model's and,
/// ADR 0008 amendment 2026-10-08, its drafter's) pinned, strictly parsed and
/// completed with the defaults. ADR 0040 §9: the pinning is shared with a
/// role's deployment check (`keystone_config::deployment_pin`).
pub async fn prepare(
    text: &str,
    endpoint: &reqwest::Url,
    host: Option<&Value>,
) -> Result<Value, StructuredError> {
    // Owner rule 2026-09-25: a private repository is pinned with the token
    // in `KEYSTONE_HF_TOKEN` (else `HF_TOKEN`); a secret is never a flag.
    let token = keystone_agent::sources::HF_TOKEN_VARIABLES
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()));
    let hub = Hub::new(endpoint.clone(), token, CLI_TOKEN_HINT);
    let home = home();
    let result = match host {
        Some(host) => deployment_pin::prepare_with_host(text, home.as_deref(), &hub, host).await,
        None => deployment_pin::prepare(text, home.as_deref(), &hub).await,
    };
    result.map_err(|error| invalid(error.to_string()))
}

/// The selected standalone role's profiles, without probing or migrating its
/// registry. Server deployments leave named profiles to per-host acceptance.
pub(crate) fn preparation_host(state_dir: &Path, config: Option<&Path>) -> Option<Value> {
    let target = crate::local_role::resolve(state_dir, config).ok()?;
    if target.role != "standalone" {
        return None;
    }
    let role_document = crate::engine::named_role_document(config, &|key| std::env::var(key).ok())
        .unwrap_or_else(|| {
            crate::local_role::role_document(&target.journal_root, crate::grammar::Role::Standalone)
        });
    let mut host = if role_document.exists() {
        let text = std::fs::read_to_string(&role_document).ok()?;
        let document = keystone_config::parse_document(&text).ok()?;
        document
            .get("host")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    let current_engines = keystone_config::registration::engines_path(&target.journal_root);
    let engines = if current_engines.exists() {
        current_engines
    } else {
        keystone_config::registration::legacy_engines_path(Some(&role_document), None)
            .filter(|path| path.exists())
            .unwrap_or(current_engines)
    };
    let registered = keystone_config::registration::EnginesFile::load_with_custom(&engines).ok()?;
    keystone_config::registration::merge_into_host(&mut host, &registered).ok()?;
    Some(host)
}

/// The endpoint the pin is asked of (owner rule 2026-09-25): `flag`
/// (`--hf-endpoint`), else `KEYSTONE_HF_ENDPOINT`, else `HF_ENDPOINT`, else the
/// role document's `model_sources.huggingface_endpoint`, else Hugging Face.
/// The role document is the host or standalone document `config` names
/// (`--config`, `KEYSTONE_CONFIG`), else the implicit standalone document under
/// the state root, when there is one. HTTPS only, except a loopback `http://`
/// origin (a local mirror or a test).
pub fn pin_endpoint(
    flag: Option<&str>,
    state_dir: &Path,
    config: Option<&Path>,
) -> Result<reqwest::Url, StructuredError> {
    pin_endpoint_with(flag, &|key| std::env::var(key).ok(), state_dir, config)
}

/// [`pin_endpoint`], reading the environment through `get`.
fn pin_endpoint_with(
    flag: Option<&str>,
    get: &dyn Fn(&str) -> Option<String>,
    state_dir: &Path,
    config: Option<&Path>,
) -> Result<reqwest::Url, StructuredError> {
    let env = |key: &str| get(key).filter(|value| !value.is_empty());
    let config = config
        .map(Path::to_path_buf)
        .or_else(|| env("KEYSTONE_CONFIG").map(PathBuf::from));
    let (name, text) = match (
        flag,
        env(keystone_config::model_settings::HF_ENDPOINT_ENV),
        env(HF_ENDPOINT_ENV),
    ) {
        (Some(flag), _, _) => ("--hf-endpoint", flag.to_owned()),
        (None, Some(value), _) => (keystone_config::model_settings::HF_ENDPOINT_ENV, value),
        (None, None, Some(value)) => (HF_ENDPOINT_ENV, value),
        (None, None, None) => match document_endpoint(state_dir, config.as_deref()) {
            Some(value) => ("model_sources.huggingface_endpoint", value),
            None => ("endpoint", DEFAULT_HUGGINGFACE_ENDPOINT.to_owned()),
        },
    };
    hub_endpoint(name, &text).map_err(invalid)
}

/// `model_sources.huggingface_endpoint` of the host document `config` names
/// (or its standalone `host:` block), else of the implicit standalone
/// document; `None` when there is no such document or it names none. Best
/// effort: an unreadable document states nothing here (the role refuses it).
fn document_endpoint(state_dir: &Path, config: Option<&Path>) -> Option<String> {
    let path = config
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state_dir.join("config").join("standalone.yaml"));
    let text = std::fs::read_to_string(path).ok()?;
    let document = keystone_config::parse_document(&text).ok()?;
    let sources = match document["kind"].as_str() {
        Some("standalone") => &document["host"]["model_sources"],
        _ => &document["model_sources"],
    };
    sources["huggingface_endpoint"].as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    // T14 T26 / SPEC §7.2, issue #337: a known unsupported split is refused
    // before even pinning a remote model or drafter, not after network work.
    #[tokio::test]
    async fn llamacpp_split_is_refused_before_contacting_the_model_hub() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = requests.clone();
        let app = axum::Router::new().fallback(axum::routing::get(move || {
            let counted = counted.clone();
            async move {
                counted.fetch_add(1, Ordering::SeqCst);
                axum::Json(serde_json::json!({"sha": "0123456789abcdef0123456789abcdef01234567"}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            reqwest::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for engine in ["engine: llamacpp", "runtime_profile: llamacpp"] {
            let error = prepare(
                &format!(
                    "name: split\n{engine}\nmodel: {{hf: example/model, draft: {{hf: example/draft}}}}\n\
                     engine_config:\n  accept_extra_args: true\n  extra_args: [--cpu-moe]\n"
                ),
                &endpoint,
                None,
            ).await.unwrap_err();
            assert!(
                error.message.contains("llamacpp_split_memory_unsupported"),
                "{error:?}"
            );
            assert!(error.message.contains("--cpu-moe"), "{error:?}");
        }
        for (options, args) in [
            (
                serde_json::json!({"llamacpp": {"n_gpu_layers": 20}}),
                serde_json::json!([]),
            ),
            (serde_json::json!({}), serde_json::json!(["--cpu-moe"])),
        ] {
            let host = serde_json::json!({"runtime_profiles": {
                "local-llamacpp": {"engine": "llamacpp", "args": args}
            }});
            let document = serde_json::json!({
                "name": "split", "runtime_profile": "local-llamacpp",
                "model": {"hf": "example/model"}, "engine_config": options,
            });
            let error = prepare(&document.to_string(), &endpoint, Some(&host))
                .await
                .unwrap_err();
            assert!(
                error.message.contains("llamacpp_split_memory_unsupported"),
                "{error:?}"
            );
        }
        let directory = tempfile::tempdir().unwrap();
        let fixture: Value = serde_json::from_str(include_str!(
            "../../keystone-config/tests/fixtures/effective-vllm-golden.json"
        ))
        .unwrap();
        let mut host = fixture["input"]["host"].clone();
        host["state_dir"] = serde_json::json!(directory.path().join("host"));
        host["identity_dir"] = serde_json::json!(directory.path().join("host/identity"));
        let profile = &mut host["runtime_profiles"]["local"];
        profile["engine"] = serde_json::json!("llamacpp");
        profile["executable"] = serde_json::json!("/opt/llama.cpp/bin/llama-server");
        profile["build_fingerprint"] = serde_json::json!("1.1.0+17152752");
        profile["security"]["deep_park"] = serde_json::json!("disabled");
        profile["args"] = serde_json::json!(["--cpu-moe"]);
        let role = directory.path().join("standalone.yaml");
        std::fs::create_dir_all(directory.path().join("identity")).unwrap();
        std::fs::write(
            directory.path().join("identity/credentials"),
            "admin_token: fixture-token\n",
        )
        .unwrap();
        std::fs::write(
            &role,
            serde_json::json!({
                "kind": "standalone", "host": {"runtime_profiles": host["runtime_profiles"]}
            })
            .to_string(),
        )
        .unwrap();
        let known_host = preparation_host(directory.path(), Some(&role)).unwrap();
        let error = prepare(
            "name: installed\nruntime_profile: local\nmodel: {hf: example/model}\n",
            &endpoint,
            Some(&known_host),
        )
        .await
        .unwrap_err();
        assert!(
            error.message.contains("llamacpp_split_memory_unsupported"),
            "{error:?}"
        );
        // Registered profiles also resolve when standalone declares no host block.
        std::fs::write(&role, "kind: standalone\n").unwrap();
        let engines = keystone_config::registration::engines_path(directory.path());
        std::fs::create_dir_all(engines.parent().unwrap()).unwrap();
        std::fs::write(
            &engines,
            serde_json::json!({
                "schema_version": 1, "kind": "engines", "runtime_profiles": host["runtime_profiles"]
            })
            .to_string(),
        )
        .unwrap();
        let known_host = preparation_host(directory.path(), Some(&role)).unwrap();
        let error = prepare(
            "name: registered\nruntime_profile: local\nmodel: {hf: example/model}\n",
            &endpoint,
            Some(&known_host),
        )
        .await
        .unwrap_err();
        assert!(
            error.message.contains("llamacpp_split_memory_unsupported"),
            "{error:?}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        // A named custom profile takes precedence over the literal family.
        // Its manifest arguments are not built-in placement settings.
        let host = serde_json::json!({"runtime_profiles": {
            "llamacpp": {"engine": "custom", "args": ["--cpu-moe"]}
        }});
        let document = prepare(
            "name: custom\nengine: llamacpp\nmodel: {hf: example/model}\n",
            &endpoint,
            Some(&host),
        )
        .await
        .unwrap();
        assert_eq!(document["runtime_profile"], "llamacpp");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // A server target must not borrow a co-located host or stale standalone profile.
        let server_state = tempfile::Builder::new()
            .prefix("keystone-deploy-preparation-")
            .tempdir_in(std::env::var_os("HOME").expect("HOME"))
            .unwrap();
        std::fs::create_dir_all(server_state.path().join("identity")).unwrap();
        std::fs::create_dir_all(server_state.path().join("config")).unwrap();
        let credentials = server_state.path().join("identity/server-credentials.json");
        std::fs::write(
            &credentials,
            serde_json::json!({
                "version": 1, "admin_token": "server-token-0123456789-abcdefghijklmn",
                "api_key": "server-api-key-0123456789-abcdefghijklmn"
            })
            .to_string(),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(server_state.path(), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        std::fs::set_permissions(
            server_state.path().join("identity"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut unrelated_host = fixture["input"]["host"].clone();
        let profile = &mut unrelated_host["runtime_profiles"]["local"];
        profile["engine"] = serde_json::json!("llamacpp");
        profile["executable"] = serde_json::json!("/opt/llama.cpp/bin/llama-server");
        profile["build_fingerprint"] = serde_json::json!("1.1.0+17152752");
        profile["security"]["deep_park"] = serde_json::json!("disabled");
        profile["args"] = serde_json::json!(["--cpu-moe"]);
        std::fs::write(
            server_state.path().join("config/host.yaml"),
            unrelated_host.to_string(),
        )
        .unwrap();
        std::fs::write(
            server_state.path().join("config/standalone.yaml"),
            serde_json::json!({"kind":"standalone","host":unrelated_host}).to_string(),
        )
        .unwrap();
        assert_eq!(
            crate::local_role::resolve(server_state.path(), None)
                .unwrap()
                .role,
            "server"
        );
        let unknown_host = preparation_host(server_state.path(), None);
        assert!(unknown_host.is_none());
        prepare(
            "name: remote\nruntime_profile: local\nmodel: {hf: example/model}\n",
            &endpoint,
            unknown_host.as_ref(),
        )
        .await
        .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        server.abort();
    }

    // T14 (ADR 0008 amendment 2026-10-08): a drafter's `hf:` reference is
    // pinned to the commit it names now, beside the model's own, so the
    // server only ever stores pinned sources.
    #[tokio::test]
    async fn a_drafters_hugging_face_reference_is_pinned_with_the_models() {
        const MODEL: &str = "0123456789abcdef0123456789abcdef01234567";
        const DRAFT: &str = "89abcdef0123456789abcdef0123456789abcdef";
        let app = axum::Router::new()
            .route(
                "/api/models/org/model/revision/main",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"sha": MODEL})) }),
            )
            .route(
                "/api/models/acme/draft/revision/v2",
                axum::routing::get(|| async { axum::Json(serde_json::json!({"sha": DRAFT})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoint = reqwest::Url::parse(&origin).unwrap();
        let document = prepare(
            "name: m\nengine: sglang\nmodel: {hf: org/model, draft: {hf: acme/draft@v2}}\n",
            &endpoint,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            document["model"]["source"],
            serde_json::json!({"type": "huggingface", "repo": "org/model", "revision": MODEL})
        );
        assert_eq!(
            document["model"]["draft"],
            serde_json::json!({"type": "huggingface", "repo": "acme/draft", "revision": DRAFT})
        );
        // A drafter reference the hub does not know is refused under its name.
        let error = prepare(
            &format!("name: m\nengine: sglang\nmodel: {{hf: org/model@{MODEL}, draft: {{hf: acme/x}}}}\n"),
            &endpoint,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            error.message.starts_with("model.draft.hf: "),
            "{}",
            error.message
        );
    }

    // T03 (owner rule 2026-09-25: every setting three ways): the endpoint a
    // `hf:` reference is pinned against follows `--hf-endpoint` >
    // `KEYSTONE_HF_ENDPOINT` > `HF_ENDPOINT` > the role document's
    // `model_sources.huggingface_endpoint` (a named host document, or the
    // standalone document's `host:` block) > Hugging Face.
    #[test]
    fn the_pin_endpoint_follows_flag_env_document_default() {
        let dir = tempfile::TempDir::new().unwrap();
        let host = dir.path().join("host.yaml");
        std::fs::write(
            &host,
            "kind: host\nmodel_sources:\n  huggingface_endpoint: https://host-doc.example\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        std::fs::write(
            dir.path().join("config/standalone.yaml"),
            "kind: standalone\nhost:\n  model_sources:\n    huggingface_endpoint: https://implicit.example\n",
        )
        .unwrap();
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            }
        };
        let all: &[(&str, &str)] = &[
            ("KEYSTONE_HF_ENDPOINT", "https://keystone-env.example"),
            ("HF_ENDPOINT", "https://tools-env.example"),
        ];
        let tools: &[(&str, &str)] = &[("HF_ENDPOINT", "https://tools-env.example")];
        let named: &[(&str, &str)] = &[("KEYSTONE_CONFIG", "/nowhere/host.yaml")];
        let seen = |flag: Option<&str>, get: &dyn Fn(&str) -> Option<String>, config| {
            pin_endpoint_with(flag, get, dir.path(), config)
                .unwrap()
                .as_str()
                .trim_end_matches('/')
                .to_owned()
        };
        assert_eq!(
            seen(Some("https://flag.example"), &env(all), Some(&host)),
            "https://flag.example"
        );
        assert_eq!(
            seen(None, &env(all), Some(&host)),
            "https://keystone-env.example"
        );
        assert_eq!(
            seen(None, &env(tools), Some(&host)),
            "https://tools-env.example"
        );
        assert_eq!(
            seen(None, &env(&[]), Some(&host)),
            "https://host-doc.example"
        );
        assert_eq!(seen(None, &env(&[]), None), "https://implicit.example");
        // A named document that cannot be read states nothing.
        assert_eq!(seen(None, &env(named), None), "https://huggingface.co");
        // Not https and not loopback: refused, naming the source.
        let error = pin_endpoint_with(Some("http://mirror.example"), &env(&[]), dir.path(), None)
            .unwrap_err();
        assert!(error.message.contains("--hf-endpoint"), "{}", error.message);
    }
}
