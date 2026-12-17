//! SPEC §13.3 / T67 (issue #371): what a local model directory must hold
//! before vLLM or SGLang is started from it.
//!
//! Both engines start with the Hub offline switches pinned, so a directory
//! (or a partial `model.source.huggingface.files` snapshot) without a config
//! or tokenizer file cannot fetch what it lacks. The launch is refused by
//! name before any effect instead of failing late inside the engine. The
//! refusal is one closed code naming what is missing, never a path or value.

use std::path::Path;

use crate::effective::EffectiveDeployment;
use crate::engine_policy::Engine;

/// The model directory holds no config file.
pub const MISSING_CONFIG: &str = "source_incomplete:config";
/// The model directory holds no tokenizer vocabulary file.
pub const MISSING_TOKENIZER: &str = "source_incomplete:tokenizer";
/// The draft model's directory holds no config file.
pub const MISSING_DRAFT_CONFIG: &str = "source_incomplete:draft_config";

/// Every closed code this check refuses with.
pub const CODES: &[&str] = &[MISSING_CONFIG, MISSING_TOKENIZER, MISSING_DRAFT_CONFIG];

/// Config files that satisfy a local checkpoint for vLLM and SGLang loaders
/// (`config.json` for standard Hugging Face checkpoints; `params.json` for
/// Mistral-format checkpoints loaded by `mistral_common` / vLLM).
pub const CONFIG_FILES: &[&str] = &["config.json", "params.json"];

/// Tokenizer vocabulary/model files accepted by `transformers`, vLLM, SGLang,
/// and `mistral_common` loaders (at least one must be present alongside a
/// config file unless overridden). Metadata-only `tokenizer_config.json` is
/// deliberately excluded because it carries no vocabulary on its own.
pub const TOKENIZER_FILES: &[&str] = &[
    "tokenizer.json",
    "tokenizer.model",
    "tokenizer.model.v3",
    "tekken.json",
    "spiece.model",
    "sentencepiece.bpe.model",
    "vocab.json",
    "vocab.txt",
    "tiktoken.model",
    // Qwen's first-generation checkpoints (for example Qwen/Qwen-7B) ship
    // their vocabulary under this name, loaded by the repository's own
    // tokenizer class.
    "qwen.tiktoken",
];

/// Which files [`check_local_hf_source`] requires in a local checkpoint
/// directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalHfSourceCheck {
    pub require_config: bool,
    pub require_tokenizer: bool,
}

impl LocalHfSourceCheck {
    /// Standard target model: requires both a config file and a tokenizer file.
    pub const TARGET: Self = Self {
        require_config: true,
        require_tokenizer: true,
    };

    /// Speculative draft model (for example EAGLE or MTP heads): consumes
    /// target token IDs rather than raw text, so a config file is required
    /// but a separate tokenizer is not.
    pub const DRAFT: Self = Self {
        require_config: true,
        require_tokenizer: false,
    };

    /// The check for a vLLM launch, honouring admitted pass-through overrides
    /// (`--tokenizer` skips the tokenizer check; `--hf-config-path` skips the
    /// config check).
    pub fn from_vllm_args<'a>(args: impl IntoIterator<Item = &'a str>) -> Self {
        let mut check = Self::TARGET;
        for arg in args {
            if arg == "--tokenizer" || arg.starts_with("--tokenizer=") {
                check.require_tokenizer = false;
            } else if arg == "--hf-config-path" || arg.starts_with("--hf-config-path=") {
                check.require_config = false;
            }
        }
        check
    }
}

/// What a local checkpoint directory lacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    Config,
    Tokenizer,
}

/// Whether the directory `root` holds what `check` requires. Only an existing
/// directory is checked: any other path (a name the engine resolves itself, a
/// path a test never created) passes.
pub fn check_local_hf_source(root: &Path, check: LocalHfSourceCheck) -> Result<(), Missing> {
    if !root.is_dir() {
        return Ok(());
    }
    let holds = |names: &[&str]| names.iter().any(|name| root.join(name).is_file());
    if check.require_config && !holds(CONFIG_FILES) {
        return Err(Missing::Config);
    }
    if check.require_tokenizer && !holds(TOKENIZER_FILES) {
        return Err(Missing::Tokenizer);
    }
    Ok(())
}

/// The value of the last `--flag value` or `--flag=value` among `args`.
fn pass_through<'a>(args: impl IntoIterator<Item = &'a str>, flag: &str) -> Option<&'a str> {
    let mut value = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == flag {
            value = args.next();
        } else if let Some(stated) = arg
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            value = Some(stated);
        }
    }
    value
}

/// Whether a vLLM pass-through that names an absolute local path names
/// something that can stand in for the model directory's own file: the path
/// must be a regular file or a directory holding one of `names`. Any other
/// value (a name the engine resolves itself) is not checked.
fn pass_through_holds(target: Option<&str>, names: &[&str]) -> bool {
    let Some(path) = target.map(Path::new).filter(|path| path.is_absolute()) else {
        return true;
    };
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    metadata.is_file() || (metadata.is_dir() && names.iter().any(|name| path.join(name).is_file()))
}

/// SPEC §13.3 / T67: the closed code a launch of `effective` is refused with
/// on this machine when its model directory, or its draft model's, lacks a
/// file the engine cannot start offline without. Only vLLM and SGLang are
/// checked. A draft model needs a config file and no tokenizer. A vLLM
/// `--tokenizer` or `--hf-config-path` pass-through stands in for the model
/// directory's file, and is itself refused when it names an absolute local
/// path that is missing or holds no such file.
pub fn check_effective(effective: &EffectiveDeployment) -> Result<(), &'static str> {
    let check = match effective.profile.engine {
        Engine::Vllm => {
            let args = || {
                effective
                    .profile
                    .args
                    .iter()
                    .chain(effective.engine_config.extra_args())
                    .map(String::as_str)
            };
            if !pass_through_holds(pass_through(args(), "--hf-config-path"), CONFIG_FILES) {
                return Err(MISSING_CONFIG);
            }
            if !pass_through_holds(pass_through(args(), "--tokenizer"), TOKENIZER_FILES) {
                return Err(MISSING_TOKENIZER);
            }
            LocalHfSourceCheck::from_vllm_args(args())
        }
        Engine::Sglang => LocalHfSourceCheck::TARGET,
        _ => return Ok(()),
    };
    if let Some(root) = effective.model.resolved_path.as_deref() {
        check_local_hf_source(Path::new(root), check).map_err(|missing| match missing {
            Missing::Config => MISSING_CONFIG,
            Missing::Tokenizer => MISSING_TOKENIZER,
        })?;
    }
    if let Some(draft) = effective.drafter_location() {
        check_local_hf_source(&draft.path, LocalHfSourceCheck::DRAFT)
            .map_err(|_| MISSING_DRAFT_CONFIG)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // T67 (issue #371): what the check accepts and refuses.
    #[test]
    fn t67_local_source_check_refuses_missing_config_or_tokenizer() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path();
        let target = LocalHfSourceCheck::TARGET;

        // Empty directory: missing config file.
        assert_eq!(check_local_hf_source(path, target), Err(Missing::Config));

        // Has config.json but no tokenizer file (a partial files recipe).
        std::fs::write(path.join("config.json"), "{}").unwrap();
        assert_eq!(check_local_hf_source(path, target), Err(Missing::Tokenizer));

        // Metadata-only tokenizer_config.json carries no vocabulary.
        let tok_cfg = path.join("tokenizer_config.json");
        std::fs::write(&tok_cfg, "{}").unwrap();
        assert_eq!(check_local_hf_source(path, target), Err(Missing::Tokenizer));
        std::fs::remove_file(&tok_cfg).unwrap();

        // A directory of an accepted name is not a file.
        let dir = path.join("tokenizer.json");
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(check_local_hf_source(path, target), Err(Missing::Tokenizer));
        std::fs::remove_dir(&dir).unwrap();

        // Every accepted tokenizer file satisfies the check on its own.
        for name in TOKENIZER_FILES {
            let file = path.join(name);
            std::fs::write(&file, "{}").unwrap();
            assert_eq!(check_local_hf_source(path, target), Ok(()), "{name}");
            std::fs::remove_file(&file).unwrap();
        }
        assert!(TOKENIZER_FILES.contains(&"qwen.tiktoken"));
        assert!(!TOKENIZER_FILES.contains(&"tokenizer_config.json"));

        // Draft model: a config without a tokenizer is valid.
        assert_eq!(
            check_local_hf_source(path, LocalHfSourceCheck::DRAFT),
            Ok(())
        );

        // Mistral-format directory: params.json with its own tokenizer names.
        std::fs::remove_file(path.join("config.json")).unwrap();
        std::fs::write(path.join("params.json"), "{}").unwrap();
        for name in ["tokenizer.model.v3", "tekken.json"] {
            let file = path.join(name);
            std::fs::write(&file, "").unwrap();
            assert_eq!(check_local_hf_source(path, target), Ok(()), "{name}");
            std::fs::remove_file(&file).unwrap();
        }

        // vLLM pass-through overrides skip the corresponding requirement.
        let tok_override = LocalHfSourceCheck::from_vllm_args(["--tokenizer", "/other/tok"]);
        assert_eq!(
            tok_override,
            LocalHfSourceCheck {
                require_config: true,
                require_tokenizer: false,
            }
        );
        assert_eq!(check_local_hf_source(path, tok_override), Ok(()));
        std::fs::remove_file(path.join("params.json")).unwrap();
        assert_eq!(
            check_local_hf_source(path, tok_override),
            Err(Missing::Config)
        );
        let both = LocalHfSourceCheck::from_vllm_args([
            "--hf-config-path=/other/cfg",
            "--tokenizer=/other/tok",
        ]);
        assert_eq!(check_local_hf_source(path, both), Ok(()));
        // Another option that merely starts with the same letters skips nothing.
        assert_eq!(
            LocalHfSourceCheck::from_vllm_args(["--tokenizer-mode", "auto"]),
            target
        );

        // A path that is not an existing directory is not checked.
        assert_eq!(
            check_local_hf_source(Path::new("/nonexistent/synthetic/model/path"), target),
            Ok(())
        );
        std::fs::write(path.join("file"), "").unwrap();
        assert_eq!(check_local_hf_source(&path.join("file"), target), Ok(()));
    }

    fn effective() -> EffectiveDeployment {
        let all: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/f2-deployment.json")).unwrap();
        crate::effective::resolve_effective(&all["deployment"], &all["host"]).unwrap()
    }

    // T67: the closed code names what is missing, for both engines, and
    // vLLM's pass-throughs are read from the host's and the deployment's
    // arguments. Another engine is never checked.
    #[test]
    fn t67_an_effective_launch_is_refused_by_name() {
        let store = tempfile::tempdir().unwrap();
        let model = store.path().join("model");
        std::fs::create_dir(&model).unwrap();
        for engine in [Engine::Vllm, Engine::Sglang] {
            let mut resolved = effective();
            resolved.profile.engine = engine;
            resolved.model.resolved_path = Some(model.to_str().unwrap().to_owned());
            assert_eq!(
                check_effective(&resolved),
                Err(MISSING_CONFIG),
                "{engine:?}"
            );
            std::fs::write(model.join("config.json"), "{}").unwrap();
            assert_eq!(
                check_effective(&resolved),
                Err(MISSING_TOKENIZER),
                "{engine:?}"
            );
            // Only vLLM takes the pass-through that names another tokenizer.
            // A name the engine resolves itself is not checked.
            let args = std::mem::replace(
                &mut resolved.profile.args,
                vec!["--tokenizer".into(), "org/tokenizer".into()],
            );
            assert_eq!(
                check_effective(&resolved).is_ok(),
                engine == Engine::Vllm,
                "{engine:?}"
            );
            if engine == Engine::Vllm {
                // An absolute local path must exist and, as a directory, hold
                // the file it stands in for.
                let elsewhere = store.path().join("elsewhere");
                let named = |flag: &str| vec![format!("{flag}={}", elsewhere.display())];
                resolved.profile.args = named("--tokenizer");
                assert_eq!(check_effective(&resolved), Err(MISSING_TOKENIZER));
                let socket = std::os::unix::net::UnixListener::bind(&elsewhere).unwrap();
                assert_eq!(check_effective(&resolved), Err(MISSING_TOKENIZER));
                drop(socket);
                std::fs::remove_file(&elsewhere).unwrap();
                std::fs::write(&elsewhere, "{}").unwrap();
                assert_eq!(check_effective(&resolved), Ok(()));
                std::fs::remove_file(&elsewhere).unwrap();
                std::fs::create_dir(&elsewhere).unwrap();
                assert_eq!(check_effective(&resolved), Err(MISSING_TOKENIZER));
                std::fs::write(elsewhere.join("tokenizer.json"), "{}").unwrap();
                assert_eq!(check_effective(&resolved), Ok(()));
                resolved.profile.args = named("--hf-config-path");
                assert_eq!(check_effective(&resolved), Err(MISSING_CONFIG));
                std::fs::write(elsewhere.join("config.json"), "{}").unwrap();
                // The config comes from elsewhere; the model directory still
                // has to hold a tokenizer.
                assert_eq!(check_effective(&resolved), Err(MISSING_TOKENIZER));
                std::fs::remove_dir_all(&elsewhere).unwrap();
            }
            resolved.profile.args = args;
            std::fs::write(model.join("tokenizer.json"), "{}").unwrap();
            assert_eq!(check_effective(&resolved), Ok(()), "{engine:?}");
            std::fs::remove_file(model.join("tokenizer.json")).unwrap();
            std::fs::remove_file(model.join("config.json")).unwrap();
            resolved.profile.engine = Engine::Llamacpp;
            assert_eq!(check_effective(&resolved), Ok(()));
        }
    }
}
