//! `keystone-config`: strict YAML config loading, schema validation, and
//! normalized JSON view production.

// ADR 0028 §5 (amendment of 2026-10-07): a group member's share of the weights.
pub mod checkpoint_layout;
// ADR 0014 §5 (owner decision 2026-09-25): context fitted to the KV grant.
pub mod context_fit;
// ADR 0031: custom engines, their manifest and its placeholders.
pub mod custom;
pub mod defaults;
// ADR 0030 §1, §7: what a deployment serving decision models may resolve to.
pub mod decisions;
pub mod drafters;
pub mod embeddings;
pub mod extractions;
// ADR 0053: custom-only asynchronous video generation (`api: videos`).
pub mod videos;
// Owner decision 2026-09-25 (ADR 0014 amendment): the minimal deployment file
// and the defaults that complete it, shared by every role.
pub mod deployment_defaults;
// ADR 0008, ADR 0040 §9: Hugging Face references pinned to commits, shared
// by `deploy model --file` and a role's deployment check.
pub mod deployment_pin;
pub mod effective;
pub mod engine_env;
// ADR 0044 / T56: declarative installation inputs and read-only preview.
pub mod engine_install;
pub mod engine_policy;
// Owner rule 2026-09-25: the engine-installation settings of a role, three
// ways (flag > environment > YAML > default), shared by host and standalone.
pub mod engine_settings;
pub mod error;
// ADR 0029 §9: the bounded GGUF header reader llama.cpp sizing uses.
pub mod gguf;
pub mod group_support;
// ADR 0028 §3: a host's group policy (peer address, rendezvous ports, require_rdma).
pub mod groups_policy;
// SPEC §10, ADR 0036 §10: one request body bound across placements.
pub mod inference_limits;
// Owner rule 2026-09-25, ADR 0044: installation job settings, three ways.
pub mod install_settings;
pub mod instances;
// ADR 0029: llama.cpp's registration constants and its `--version` line.
pub mod llamacpp;
// SPEC §13.3 / T67: what a local model directory must hold for vLLM and SGLang.
pub mod local_source;
// ADR 0033: LMCache, a private KV cache server per deployment instance.
pub mod lmcache;
// ADR 0019, design §9: the one-time move of the old loopback inference bind.
// ADR 0008: declared model sources and the host's model-source policy.
pub mod model_source;
// Owner decisions 2026-09-25: the models directory and the model-source
// switches, resolved once for every role (flag > environment > YAML > default).
pub mod model_settings;
// ADR 0024: tool-call and reasoning parsers chosen by model family.
pub mod parsers;
// ADR 0014 amendment A19: the host's bound on a launch's parked-charge growth.
pub mod parked_growth;
// ADR 0018 §2: `engines.yaml`, the keystone-owned engines file beside the role
// document, its lock, atomic write, and the merge into the host document.
pub mod registration;
pub mod remote_resources;
pub mod remote_roles;
pub mod resource_controls;
pub mod schema;
// One GPU figure and one RAM figure for the five phases of a model that restarts.
pub mod short_resources;
// Owner decision 2026-09-25: every YAML setting of a role three ways, through
// the generic `--set path=value` and `KEYSTONE_SET__PATH=value` overrides.
pub mod setting_overrides;
// SPEC §15.3: standalone values the role does not honour are refused.
pub mod standalone;
pub mod strict_yaml;
pub mod yaml_emit;
// ADR 0039: TensorFold's native 1.x line beside the 0.6 Python line.
pub mod tensorfold_native;
// ADR 0023 §2: TensorFold's build toolchain on the closed launch PATH.
pub mod toolchain;
// ADR 0028 §2: a deployment's multi-node topology and group shape.
pub mod topology;
// ADR 0037 §12: a role's `observability.tracing` settings and the collector's
// headers file.
pub mod tracing;
// Tests across the workspace write executables through this.
#[doc(hidden)]
pub mod test_support;

pub use defaults::{generate_default, resolve_startup, LoadOutcome};
pub use error::{ConfigError, ConfigErrorCode};
pub use schema::ConfigKind;
pub use strict_yaml::{parse_document, parse_strict, parse_strict_value, validate};
pub use tracing::{CallerContext, EngineTracingSetting, HostTracing, ServerTracing, TracingExport};
