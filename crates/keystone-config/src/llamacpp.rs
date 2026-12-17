//! ADR 0029: llama.cpp's `llama-server`, the fourth engine. Registration
//! constants shared by `engine add`, the roles' own installations and the
//! listings: the executable's name, the version line `--version` writes to
//! standard error, the build fingerprint made from it, and the machine-wide
//! configuration file that refuses an installation. The option tables of ADR
//! 0029 §6 (read from llama-server 0.6.0, `common/arg.cpp`), the cache types
//! and the hidden inputs of the launch environment live here too; the
//! exact-name matcher that applies them is `engine_policy.rs`'s.
use crate::engine_policy::Sensitivity;
use keystone_domain::launch::LlamacppGpuLayers;
use std::path::{Component, Path, PathBuf};

/// ADR 0029 §2: the file detection and `engine add` look for.
pub const EXECUTABLE: &str = "llama-server";

/// ADR 0029 §2: the root `/etc/llama.cpp/config.ini` is read under. Tests
/// name their own root so the result does not depend on the machine.
pub const SYSTEM_ROOT: &str = "/";

/// ADR 0029 §2, §6: llama.cpp fills every option the command line leaves unset
/// from this file, so Keystone could not see what the engine runs with.
pub const SYSTEM_CONFIG_FILE: &str = "etc/llama.cpp/config.ini";

/// ADR 0029 §2: each release's tag commit, so a build of the tag configured
/// without `-DLLAMA_BUILD_IS_DEV=OFF` (which reports `<v>-dev`) counts as that
/// release.
pub const RELEASE_COMMITS: &[(&str, &str)] = &[
    ("0.6.0", "d812350"),
    ("0.7.0", "620d222"),
    ("0.9.0", "cd959ba"),
    ("1.0.0", "b1b770d9"),
    ("1.1.0", "17152752"),
];

/// Git's shortest abbreviation; a commit compared with a tag's is at least
/// this long.
const MIN_COMMIT_LEN: usize = 7;
const MAX_VERSION_LEN: usize = 128;
const MAX_COMMIT_LEN: usize = 64;

/// `/etc/llama.cpp/config.ini` under `root`.
pub fn system_config_file(root: &Path) -> PathBuf {
    root.join(SYSTEM_CONFIG_FILE)
}

/// ADR 0029 §2: why an installation on a machine with the system
/// configuration file is refused, or `None` when there is none. Any entry at
/// that path counts (`symlink_metadata`, not followed): llama.cpp would read it.
pub fn system_config_refusal(root: &Path) -> Option<String> {
    let file = system_config_file(root);
    std::fs::symlink_metadata(&file).ok().map(|_| {
        format!(
            "{} exists; llama.cpp fills every option Keystone leaves unset from it, so \
             llama-server would run with settings Keystone cannot see; remove it to use \
             llama.cpp on this machine",
            file.display()
        )
    })
}

/// ADR 0029 §2: what `llama-server --version` reports, as
/// `version: <v> (build <n>, commit <h>)`. The build number counts the
/// commits in the clone, so it is not kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlamacppBuild {
    pub version: String,
    pub commit: String,
}

fn version_token(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_VERSION_LEN
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn commit_token(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_COMMIT_LEN
        && text.bytes().all(|b| b.is_ascii_alphanumeric())
}

impl LlamacppBuild {
    /// The `version:` line of `--version`'s standard error. Every other line
    /// (the compiler line, backend notices) is ignored; a malformed version
    /// line, or none, is `None`.
    pub fn parse_version_output(text: &str) -> Option<Self> {
        text.lines()
            .map(str::trim)
            .find_map(|line| line.strip_prefix("version: "))
            .and_then(Self::parse_version_line)
    }

    /// `<v> (build <n>, commit <h>)`.
    fn parse_version_line(rest: &str) -> Option<Self> {
        let (version, rest) = rest.split_once(" (build ")?;
        let (build, rest) = rest.split_once(", commit ")?;
        let commit = rest.strip_suffix(')')?;
        (version_token(version)
            && !build.is_empty()
            && build.bytes().all(|b| b.is_ascii_digit())
            && commit_token(commit))
        .then(|| Self {
            version: version.to_owned(),
            commit: commit.to_owned(),
        })
    }

    /// ADR 0029 §2: the profile's `build_fingerprint`, `<v>+<h>`.
    pub fn fingerprint(&self) -> String {
        format!("{}+{}", self.version, self.commit)
    }

    /// A `build_fingerprint` read back. One without a commit (a role's
    /// stated fingerprint, or a version read from a library name) is the
    /// version alone with an empty commit.
    pub fn from_fingerprint(fingerprint: &str) -> Option<Self> {
        let (version, commit) = fingerprint.split_once('+').unwrap_or((fingerprint, ""));
        (version_token(version) && (commit.is_empty() || commit_token(commit))).then(|| Self {
            version: version.to_owned(),
            commit: commit.to_owned(),
        })
    }

    /// ADR 0029 §2: the release this build counts as: its version, or a
    /// `<v>-dev` build of `<v>`'s tag commit as `<v>`.
    pub fn release(&self) -> &str {
        match self.version.strip_suffix("-dev") {
            Some(base) if self.is_tag_commit(base) => base,
            _ => &self.version,
        }
    }

    fn is_tag_commit(&self, release: &str) -> bool {
        let commit = self.commit.to_ascii_lowercase();
        commit.len() >= MIN_COMMIT_LEN
            && RELEASE_COMMITS.iter().any(|(version, tag)| {
                *version == release && (commit.starts_with(tag) || tag.starts_with(&commit))
            })
    }
}

/// ADR 0029 §6: options Keystone renders on every launch (`--mmproj` when the
/// deployment names a projector; the layer split, ADR 0029 §6 as amended by
/// ADR 0035 §4, on a launch on several GPUs only). Each row is one
/// llama-server 0.6.0 option with every long spelling its parser accepts:
/// aliases and negative forms.
pub const RESERVED_RENDERED: &[&[&str]] = &[
    &["--host"],
    &["--port"],
    &["--model"],
    &["--alias"],
    &["--ctx-size"],
    &["--parallel"],
    &["--kv-unified", "--no-kv-unified"],
    &["--kv-unified-per-slot"],
    &["--gpu-layers", "--n-gpu-layers"],
    &["--cache-type-k"],
    &["--cache-type-v"],
    &["--fit"],
    &["--fit-target"],
    &["--fit-ctx"],
    &["--cache-ram"],
    &["--context-shift", "--no-context-shift"],
    &["--metrics"],
    &["--slots", "--no-slots"],
    &["--offline"],
    &["--ui", "--webui", "--no-ui", "--no-webui"],
    &["--cors-origins"],
    &["--cors-methods"],
    &["--cors-headers"],
    &["--cors-credentials", "--no-cors-credentials"],
    &["--mmproj"],
    &["--ple", "--shard"],
    // ADR 0035 §4 (owner decision 5): only `--split-mode layer` is rendered;
    // `row` and `tensor` are never, and no deployment or host passes any.
    &["--split-mode"],
    &["--tensor-split"],
    &["--main-gpu"],
];

/// ADR 0029 §6: options Keystone never renders and a deployment or host may
/// not pass: the engine key, its own idle unload, router mode, RPC, slot
/// files, other listeners and routes, logs (request logging stays off, SPEC
/// §13.3), model sources and presets (Keystone materializes checkpoints, ADR
/// 0008), the built-in agent surface, the device choice (the GPUs Keystone
/// chose, ADR 0019, ADR 0035 §4: the namespace narrows the engine to them),
/// embedding and reranking (v1 serves chat), and the options that print and
/// exit.
pub const RESERVED_NEVER_RENDERED: &[&[&str]] = &[
    &["--api-key"],
    &["--api-key-file"],
    &["--sleep-idle-seconds"],
    &["--models-dir"],
    &["--models-preset"],
    &["--models-max"],
    &["--models-autoload", "--no-models-autoload"],
    &["--models-memory-margin"],
    // ADR 0029 §6: no tunnel around the owned listener boundary.
    &["--connect"],
    &["--connect-code"],
    &["--rpc"],
    &["--slot-save-path"],
    // ADR 0029 release audit: ngram-cache saves generated request state on exit.
    // No path approval can supply SPEC §12's missing retention/accounting contract.
    &["--lookup-cache-dynamic"],
    &["--cache-idle-slots", "--no-cache-idle-slots"],
    &["--props"],
    &["--reuse-port"],
    &["--path"],
    &["--api-prefix"],
    &["--ssl-key-file"],
    &["--ssl-cert-file"],
    &["--log-file"],
    &["--log-prompts-dir"],
    &["--verbose", "--log-verbose"],
    &["--verbosity", "--log-verbosity"],
    &["--hf-repo"],
    &["--hf-file"],
    &["--hf-token"],
    &["--model-url"],
    &["--docker-repo"],
    &["--mmproj-url"],
    &["--spec-draft-hf", "--hf-repo-draft"],
    &["--embd-gemma-default"],
    &["--fim-qwen-1.5b-default"],
    &["--fim-qwen-3b-default"],
    &["--fim-qwen-7b-default"],
    &["--fim-qwen-7b-spec"],
    &["--fim-qwen-14b-spec"],
    &["--fim-qwen-30b-default"],
    &["--gpt-oss-20b-default"],
    &["--gpt-oss-120b-default"],
    &["--vision-gemma-4b-default"],
    &["--vision-gemma-12b-default"],
    &["--spec-default"],
    &["--tools"],
    &["--tools-runtime"],
    &["--agent", "--no-agent"],
    &["--mcp-servers-config"],
    &["--mcp-servers-json"],
    &[
        "--ui-mcp-proxy",
        "--webui-mcp-proxy",
        "--no-ui-mcp-proxy",
        "--no-webui-mcp-proxy",
    ],
    // ADR 0029 release audit: no tools/UI or private-network fetch bypass.
    &["--allow-unauthenticated-tools"],
    &["--media-allow-private-urls"],
    &["--ui-agent"],
    &["--ui-mcp-proxy-allow-private-urls"],
    &["--device"],
    &["--spec-draft-device", "--device-draft"],
    &["--mmproj-device"],
    &["--embedding", "--embeddings"],
    &["--rerank", "--reranking"],
    &["--pooling"],
    &["--help", "--usage"],
    &["--version"],
    &["--list-devices"],
    &["--cache-list"],
    &["--completion-bash"],
];

/// ADR 0029 §5, §9: the reserved options a typed field renders, so a
/// refusal names the field to set instead.
pub const TYPED_OPTIONS: &[(&str, &str)] = &[
    ("--ctx-size", "context_length"),
    ("--parallel", "max_concurrent_requests"),
    ("--cache-type-k", "kv_cache_dtype"),
    ("--cache-type-v", "kv_cache_dtype"),
    ("--gpu-layers", "llamacpp.n_gpu_layers"),
    ("--n-gpu-layers", "llamacpp.n_gpu_layers"),
    ("--model", "llamacpp.gguf_file"),
    ("--mmproj", "llamacpp.mmproj_file"),
    ("--ple", "llamacpp.ple_file"),
    ("--shard", "llamacpp.ple_file"),
];

/// ADR 0029 §6, §8 (ADR 0014 §8): options the host approves by name. The
/// path options' values must lie inside `security.approved_paths`;
/// `--video-ffmpeg-dir` names programs llama-server runs.
pub const SENSITIVE: &[(&[&str], Sensitivity)] = &[
    (&["--spec-draft-model", "--model-draft"], PATH),
    (&["--lora"], PATH),
    (&["--lora-scaled"], PATH),
    (&["--control-vector"], PATH),
    (&["--control-vector-scaled"], PATH),
    (&["--chat-template-file"], PATH),
    (&["--grammar-file"], PATH),
    (&["--json-schema-file"], PATH),
    (&["--lookup-cache-static"], PATH),
    (&["--media-path"], PATH),
    (&["--video-ffmpeg-dir"], Sensitivity::Code),
];

const PATH: Sensitivity = Sensitivity::Path {
    checkpoint_exempt: false,
};

/// Path options whose value is a comma-separated list (`parse_csv_row`).
const PATH_LISTS: &[&str] = &["--lora", "--control-vector"];
/// Path options whose value is a comma-separated list of `<path>:<scale>`.
const SCALED_PATH_LISTS: &[&str] = &["--lora-scaled", "--control-vector-scaled"];

/// The row of `table` naming `name` (an exact, normalized long name).
fn row_of<'a>(table: &'a [&'a [&'a str]], name: &str) -> Option<&'a [&'a str]> {
    table.iter().copied().find(|row| row.contains(&name))
}

/// ADR 0029 §6: whether `name` (normalized: lower case, `_` spelled `-`, no
/// `=value`) is a reserved llama-server option in any of its spellings.
pub fn is_reserved(name: &str) -> bool {
    row_of(RESERVED_RENDERED, name).is_some() || row_of(RESERVED_NEVER_RENDERED, name).is_some()
}

/// ADR 0036 §2: the option Keystone renders on an embeddings deployment
/// (never passed by the user: `--embedding`/`--embeddings` stay reserved).
pub const EMBEDDINGS_OPTION: &str = "--embeddings";

/// ADR 0036 §2: whether `name` (normalized) is `--pooling`, ordinary on an
/// embeddings deployment (any value but `none`) and reserved elsewhere.
pub fn is_pooling(name: &str) -> bool {
    name == "--pooling"
}

/// ADR 0014 open issue 5: llama-server options whose name has a sensitive
/// shape but whose value is none of those things: `--no-host` turns off a
/// host memory buffer and opens nothing.
pub const ORDINARY_SHAPED: &[&str] = &["--no-host"];

/// The typed field a reserved option renders, when one does.
pub fn typed_field(name: &str) -> Option<&'static str> {
    TYPED_OPTIONS
        .iter()
        .find(|(option, _)| *option == name)
        .map(|(_, field)| *field)
}

/// ADR 0014 §8: the sensitivity of a listed option in any of its spellings,
/// and every spelling of it (an approval of one spelling approves the option).
pub fn sensitive(name: &str) -> Option<(&'static [&'static str], Sensitivity)> {
    SENSITIVE
        .iter()
        .find(|(row, _)| row.contains(&name))
        .map(|(row, kind)| (*row, *kind))
}

/// One option however it is spelled: its table row's first name, else the
/// name with a `--no-` negation folded onto its base (llama-server's negative
/// forms are the same option), so two spellings of one option are a
/// duplicate.
pub fn option_key(name: &str) -> String {
    for table in [RESERVED_RENDERED, RESERVED_NEVER_RENDERED] {
        if let Some(row) = row_of(table, name) {
            return row[0].to_owned();
        }
    }
    if let Some((row, _)) = sensitive(name) {
        return row[0].to_owned();
    }
    match name.strip_prefix("--no-") {
        Some(base) => format!("--{base}"),
        None => name.to_owned(),
    }
}

/// ADR 0014 §8, ADR 0029 §8: the paths a path option's value names, as
/// llama-server reads them: one path, a comma-separated list (`--lora`,
/// `--control-vector`), or a list of `<path>:<scale>` (`--lora-scaled`,
/// `--control-vector-scaled`). `None` when the value cannot be read the way
/// llama-server reads it without doubt (a quote, which its list parser
/// interprets, or a scaled item without exactly one `:`): it is then refused.
pub fn path_values<'a>(name: &str, value: &'a str) -> Option<Vec<&'a str>> {
    let list = PATH_LISTS.contains(&name);
    let scaled = SCALED_PATH_LISTS.contains(&name);
    if !list && !scaled {
        return Some(vec![value]);
    }
    if value.contains('"') {
        return None;
    }
    value
        .split(',')
        .map(|item| match scaled {
            false => Some(item),
            true => match item.split(':').collect::<Vec<_>>().as_slice() {
                [path, _] => Some(*path),
                _ => None,
            },
        })
        .collect()
}

/// ADR 0029 §5 and the v1.0.0 audit: the KV cache types accepted by the
/// typed field. FP8 is one byte per scalar; model/backend restrictions
/// remain llama.cpp's (`src/llama-context.cpp`).
pub const CACHE_TYPES: &[&str] = &[
    "f32", "f16", "bf16", "f8_e4m3", "q8_0", "q4_0", "q4_1", "iq4_nl", "q5_0", "q5_1",
];

/// ADR 0029 §5: Keystone's cache type when the deployment names none.
pub const DEFAULT_CACHE_TYPE: &str = "f16";

/// llama.cpp rounds each slot's window up to a multiple of this.
pub const SLOT_ALIGNMENT: u32 = 256;

/// ADR 0029 §5: the `--ctx-size` for `context_length` tokens in each of
/// `slots` slots, `pad256(context_length) × slots`, so each slot of a cache
/// that is not unified holds the declared window. `None` when it does not
/// fit llama-server's `int` or a count is zero.
pub fn slot_pool_tokens(context_length: u32, slots: u32) -> Option<u32> {
    if context_length == 0 || slots == 0 {
        return None;
    }
    let window =
        u64::from(context_length).div_ceil(u64::from(SLOT_ALIGNMENT)) * u64::from(SLOT_ALIGNMENT);
    window
        .checked_mul(u64::from(slots))
        .filter(|tokens| *tokens <= i32::MAX as u64)
        .and_then(|tokens| u32::try_from(tokens).ok())
}

/// ADR 0029 §6: environment names llama-server reads in place of a reserved
/// option or of Keystone's listener, device and directories (every `getenv`
/// of the original tag and the v1.0.0/v1.1.0 release audit were read). A
/// profile or deployment `env` naming one is
/// refused, whatever `approved_env` says:
///
/// - option aliases: `LLAMA_ARG_*`, and the three without that prefix,
///   `LLAMA_API_KEY` (`--api-key`), `MTMD_BACKEND_DEVICE` (`--mmproj-device`)
///   and `HF_TOKEN` (`--hf-token`);
/// - the listener: `AIP_*` (`AIP_MODE=PREDICTION` replaces the port with
///   `AIP_HTTP_PORT` and moves the routes, `tools/server/server-http.cpp`);
/// - router mode: `LLAMA_SERVER_*` (`LLAMA_SERVER_ROUTER_PORT` makes the
///   process a router child that reports to that port and
///   `LLAMA_SERVER_CHILD_ROLE=download` replaces serving;
///   `LLAMA_SERVER_SLOTS_DEBUG` exposes prompts in `/slots`);
/// - the device choice (one GPU, chosen by Keystone, ADR 0019) and device
///   accounting: the ggml variables that pick or multiply backend devices,
///   load another backend, or move device allocations into host memory;
/// - cache/config/source/proxy locations and router child commands;
/// - diagnostic writers, invalid-output benchmark switches, and secondary
///   backend/plugin configuration that can escape device or retention policy.
pub const REFUSED_ENV_NAMES: &[&str] = &[
    "LLAMA_API_KEY",
    "MTMD_BACKEND_DEVICE",
    "HF_TOKEN",
    // ADR 0029 release audit: HF cache precedence is separate from LLAMA_CACHE.
    "HF_HUB_CACHE",
    "HUGGINGFACE_HUB_CACHE",
    "HF_HOME",
    "XDG_CACHE_HOME",
    "MODEL_ENDPOINT",
    "HF_ENDPOINT",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "LLAMA_APP_CMD",
    "LLAMA_MOE_CACHE_TRACE",
    "LLAMA_MOE_RANDOM_ROUTING",
    "LLAMA_MOE_AMAX_SKIP",
    "LLAMA_TRACE",
    "MTMD_DEBUG_EMBEDDINGS",
    "LLGUIDANCE_LOG_LEVEL",
    "GGML_CUDA_DEVICES",
    "GGML_CUDA_ENABLE_UNIFIED_MEMORY",
    "GGML_VK_VISIBLE_DEVICES",
    "GGML_VK_PREFER_HOST_MEMORY",
    "GGML_VK_ALLOW_SYSMEM_FALLBACK",
    "GGML_METAL_DEVICES",
    "GGML_OPENCL_PLATFORM",
    "GGML_OPENCL_DEVICE",
    "GGML_HEXAGON_DEVICES",
    "GGML_HEXAGON_NDEV",
    "GGML_HEXAGON_LIBHTP_DIR",
    "GGML_DISABLE_VULKAN",
    "GGML_SYCL_BMG_VRAM_CHECK",
    "GGML_OPENCL_KERNEL_CACHE_DIR",
    "ONEAPI_DEVICE_SELECTOR",
    "GGML_BACKEND_PATH",
    "LLAMA_CACHE",
    "XDG_CONFIG_HOME",
    "HOME",
];
/// ADR 0029 release audit: options, router/listener inputs and OpenVINO's
/// plugin/device/cache/dump configuration are owned, not arbitrary tuning.
pub const REFUSED_ENV_PREFIXES: &[&str] =
    &["LLAMA_ARG_", "LLAMA_SERVER_", "AIP_", "GGML_OPENVINO_"];

/// Whether a profile or deployment environment may not name `name` on a
/// llama.cpp profile (compared upper-cased, as `engine_env::is_owned` is).
pub fn refused_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    REFUSED_ENV_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
        || REFUSED_ENV_NAMES.contains(&upper.as_str())
}

/// The first name of a llama.cpp profile's or deployment's `env` that is
/// refused, as the closed reason `engine_env_reserved:<name>`.
pub fn refused_env<'a>(names: impl IntoIterator<Item = &'a String>) -> Option<String> {
    names
        .into_iter()
        .find(|name| refused_env_name(name))
        .map(|name| format!("engine_env_reserved:{name}"))
}

/// The longest file name `gguf_file` or `mmproj_file` may give.
const MAX_CHECKPOINT_FILE_BYTES: usize = 1024;

/// ADR 0029 §9: a file `engine_config.llamacpp.gguf_file` or `.mmproj_file`
/// names: a relative `.gguf` path inside the checkpoint, compared lexically
/// as written, so no `..`, `.`, empty or absolute component can leave it
/// (and a value names one file one way).
pub fn checkpoint_file(value: &str) -> Result<PathBuf, String> {
    let path = Path::new(value);
    let inside = !value.is_empty()
        && value.len() <= MAX_CHECKPOINT_FILE_BYTES
        && !value.contains('\0')
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if !inside {
        return Err(format!(
            "`{value}` must be a relative path inside the checkpoint, without `.` or `..`"
        ));
    }
    if !value.to_ascii_lowercase().ends_with(".gguf") {
        return Err(format!("`{value}` must name a `.gguf` file"));
    }
    Ok(path.to_path_buf())
}

/// An external per-layer embedding / Engram table shard named in
/// `engine_config.llamacpp.ple_file`: a relative `.gguf` or `.gguf_file` path
/// inside the checkpoint, checked lexically with the same confinement rules as
/// [`checkpoint_file`].
pub fn checkpoint_ple_file(value: &str) -> Result<PathBuf, String> {
    let path = Path::new(value);
    let inside = !value.is_empty()
        && value.len() <= MAX_CHECKPOINT_FILE_BYTES
        && !value.contains('\0')
        && value
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    if !inside {
        return Err(format!(
            "`{value}` must be a relative path inside the checkpoint, without `.` or `..`"
        ));
    }
    let lower = value.to_ascii_lowercase();
    if !(lower.ends_with(".gguf") || lower.ends_with(".gguf_file")) {
        return Err(format!(
            "`{value}` must name a `.gguf` or `.gguf_file` file"
        ));
    }
    Ok(path.to_path_buf())
}

/// The GPU MoE LRU cache budget in bytes when llama.cpp streams routed MoE
/// experts directly from disk without mirroring them in host RAM: requires
/// `--cpu-moe` (`-cmoe`), a positive `--moe-cache-mib <N>`, `--no-host`, and
/// that `--load-mode` is not `dio` (which pins the full host expert buffer
/// alongside the GPU LRU cache). Last spelling of each option wins.
pub fn moe_cache_budget_bytes(args: &[String]) -> Option<i64> {
    let options = crate::engine_policy::parse_options(args).ok()?;
    let mut cpu_moe = false;
    let mut no_host = false;
    let mut dio = false;
    let mut cache_mib: Option<i64> = None;
    for option in &options {
        match option.name.as_str() {
            "--cpu-moe" | "-cmoe" => cpu_moe = true,
            "--no-host" => no_host = true,
            "--moe-cache-mib" => {
                cache_mib = option
                    .value
                    .as_deref()
                    .and_then(|v| v.parse::<i64>().ok())
                    .filter(|&mib| mib > 0);
            }
            "--load-mode" | "-lm" => {
                dio = option
                    .value
                    .as_deref()
                    .is_some_and(|v| v.split('+').any(|mode| mode == "dio"));
            }
            _ => {}
        }
    }
    if cpu_moe && no_host && !dio {
        cache_mib?.checked_mul(1024 * 1024)
    } else {
        None
    }
}

/// SPEC §7.2, ADR 0031: a real discrete-GPU split needs an explicitly
/// accounted custom engine, not the built-in whole-model GPU contract.
pub const SPLIT_MEMORY_REMEDY: &str =
    "For CPU/GPU offload, register a custom engine with `keystone engine add --custom`, \
     then declare both `resources.gpu` and `resources.ram`; see \
     docs/guide/engines.md#example-llamacpp-cpu-offload";

pub(crate) fn offloads_weights(
    document: &serde_json::Value,
    engine: crate::engine_policy::Engine,
    profile_args: &[String],
) -> bool {
    use crate::context_fit::llamacpp::weights_leave_gpu;
    if engine != crate::engine_policy::Engine::Llamacpp {
        return false;
    }
    let layers = document
        .pointer("/engine_config/llamacpp/n_gpu_layers")
        .and_then(serde_json::Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .map(LlamacppGpuLayers::Count)
        .unwrap_or_default();
    weights_leave_gpu(layers, profile_args)
        || weights_leave_gpu(LlamacppGpuLayers::All, &document_args(document))
}

pub(crate) fn placement_reason(
    document: &serde_json::Value,
    engine: crate::engine_policy::Engine,
    profile_args: &[String],
    cpu_only: bool,
) -> Option<(String, &'static str)> {
    use crate::context_fit::llamacpp::{launch_derivation_refusal, DerivationRefusal};
    if engine != crate::engine_policy::Engine::Llamacpp {
        return None;
    }
    let layers = document
        .pointer("/engine_config/llamacpp/n_gpu_layers")
        .and_then(serde_json::Value::as_u64)
        .and_then(|count| u32::try_from(count).ok())
        .map(LlamacppGpuLayers::Count)
        .unwrap_or_default();
    match launch_derivation_refusal(layers, profile_args, &document_args(document), cpu_only) {
        Some((DerivationRefusal::Placement(reason), path)) => Some((reason, path)),
        _ => None,
    }
}

pub(crate) fn missing_placement_budget(path: &str, reason: &str) -> crate::ConfigError {
    crate::ConfigError::new(
        crate::ConfigErrorCode::LlamacppSplitMemoryUnsupported,
        path,
        format!(
            "cannot derive this llama.cpp deployment's memory: {reason}; declare \
             engine_config.memory.request, engine_config.memory.kv_cache, or resources. \
             The built-in engine still uses whole-model GPU accounting. {SPLIT_MEMORY_REMEDY}"
        ),
    )
}

pub(crate) fn whole_model_refusal(
    path: &str,
    detail: impl Into<String>,
    placement: Option<&str>,
) -> crate::ConfigError {
    let detail = detail.into();
    match placement {
        Some(reason) => crate::ConfigError::new(
            crate::ConfigErrorCode::LlamacppSplitMemoryUnsupported,
            path,
            format!(
                "{detail}; {reason}. The built-in llama.cpp engine reserves GPU memory \
                 for the whole model; CPU placement does not reduce that bound. \
                 Host memory for the CPU part counts only through `resources.ram`. \
                 Raise the GPU budget so it holds the whole model. {SPLIT_MEMORY_REMEDY}"
            ),
        ),
        None => {
            crate::ConfigError::new(crate::ConfigErrorCode::UnsupportedCombination, path, detail)
        }
    }
}

fn document_args(document: &serde_json::Value) -> Vec<String> {
    document
        .pointer("/engine_config/extra_args")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn declares_budget(document: &serde_json::Value) -> bool {
    document
        .get("resources")
        .is_some_and(|value| !value.is_null())
        || [
            "/engine_config/memory/request",
            "/engine_config/memory/kv_cache",
        ]
        .iter()
        .any(|path| document.pointer(path).is_some_and(|value| !value.is_null()))
}

/// Refuse only automatic sizing that placement already makes unavailable.
/// A declared request, KV cache or resources keeps its existing acceptance.
pub fn check_split_memory(
    document: &serde_json::Value,
    engine: crate::engine_policy::Engine,
    profile_args: &[String],
) -> Result<(), crate::ConfigError> {
    if engine != crate::engine_policy::Engine::Llamacpp || declares_budget(document) {
        return Ok(());
    }
    if let Some((reason, path)) = placement_reason(document, engine, profile_args, false) {
        return Err(missing_placement_budget(path, &reason));
    }
    Ok(())
}

/// Resolve installation names before an offline placement check. An exact
/// profile name wins over an engine family, including custom installations.
pub fn check_split_memory_on_host(
    document: &serde_json::Value,
    host: &serde_json::Value,
) -> Result<(), crate::ConfigError> {
    if declares_budget(document) {
        return Ok(());
    }
    if let Some((reason, path)) = placement_reason_on_host(document, host, false) {
        return Err(missing_placement_budget(path, &reason));
    }
    Ok(())
}

pub(crate) fn placement_reason_on_host(
    document: &serde_json::Value,
    host: &serde_json::Value,
    cpu_only: bool,
) -> Option<(String, &'static str)> {
    let requested = document
        .get("engine")
        .or_else(|| document.get("runtime_profile"))?
        .as_str()?;
    let Some(name) = crate::deployment_defaults::profile_on_host(requested, host) else {
        let engine = crate::engine_policy::Engine::from_name(requested)?;
        return placement_reason(document, engine, &[], cpu_only);
    };
    let profile = &host["runtime_profiles"][name];
    let engine = profile["engine"]
        .as_str()
        .and_then(crate::engine_policy::Engine::from_name)?;
    if engine != crate::engine_policy::Engine::Llamacpp {
        return None;
    }
    let args = profile["args"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    placement_reason(document, engine, &args, cpu_only)
}

/// With a budget, placement remains accepted. On a discrete card this note
/// explains the unchanged GPU reservation and the separate host-RAM charge.
pub fn split_memory_warning(
    document: &serde_json::Value,
    engine: crate::engine_policy::Engine,
    profile_args: &[String],
) -> Option<String> {
    let (reason, _) = placement_reason(document, engine, profile_args, true)?;
    Some(format!(
        "{reason}. The built-in llama.cpp engine reserves GPU memory for the whole \
         model even with CPU placement. On a discrete GPU, host memory for the CPU \
         part counts only through `resources.ram`; declaring engine_config.memory \
         alone adds no CPU-part reservation. Unified memory uses the one shared pool. \
         {SPLIT_MEMORY_REMEDY}"
    ))
}
