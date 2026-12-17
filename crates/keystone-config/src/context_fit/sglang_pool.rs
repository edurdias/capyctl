//! ADR 0014 amendment A14 (owner decision 2026-10-03): `memory.kv_cache` is
//! SGLang's KV pool, as it is vLLM's.
//!
//! SGLang sizes its pools from one static budget (`--mem-fraction-static`):
//! what the weights leave is split between the KV pool and, on a hybrid model,
//! the recurrent-state pool (`--mamba-full-memory-ratio`, about 0.9 to 1).
//! Found live on 2026-10-03 with SGLang 0.5.21, Qwen3.8-27B NVFP4 and DFlash2:
//! a 16 GiB `kv_cache` gave a 211k-token pool where vLLM held 322k, and the
//! state pool capped the running requests at 2.
//!
//! Keystone now states both pools in tokens and slots, read from the
//! checkpoint where it is read for the context fit:
//!
//! - the KV pool is `kv_cache` divided by SGLang's KV bytes per token
//!   (full-attention layers only on a gated-delta-net hybrid, plus the draft
//!   model's KV layers, or the one layer an EAGLE draft from the checkpoint's
//!   own MTP head keeps), passed as `--max-total-tokens`;
//! - on a gated-delta-net hybrid, the state pool holds
//!   [`STATE_SLOTS_PER_REQUEST`] slots per running request
//!   (`--max-mamba-cache-size`), and the running requests are the deployment's
//!   `max_concurrent_requests`, or the most of Keystone's hybrid default
//!   (`SGLANG_HYBRID_DEFAULT_RUNNING`, 8) whose state fits;
//! - the static pool (memory request less the margin) must hold the weights,
//!   the KV cache and that state. With an explicit request, a declared
//!   `max_concurrent_requests` whose state does not fit, or one running
//!   request that does not, is refused with the memory request that would
//!   hold it. A derived request (owner decision 2026-10-03) fits what it can:
//!   the state may take up to half of the margin on unified memory, the
//!   running requests are limited to what fits, and only one request that
//!   does not fit is refused. On a discrete device the margin lends nothing:
//!   the state takes up to half of the KV cache, and the KV pool holds the
//!   rest (found live 2026-10-04).
//!
//! SGLang 0.5.20 and 0.5.21 (`kv_cache_configurator.py`): an explicit
//! `max_mamba_cache_size` fixes the state pool, reserving
//! `(slots + 1) × state` plus, with speculative decoding, `(running + 1) ×
//! draft tokens × state` of intermediate states; `max_total_tokens` caps the
//! KV pool at what is left. `--enable-linear-replayssm-spec` (both versions)
//! drops the intermediate states and keeps a ReplaySSM ring and the conv
//! windows per running request plus one instead (`MambaPool.__init__`).
//! Shapes this module does not model (sliding-window or latent attention,
//! other hybrids) keep SGLang's own sizing, with the reason recorded.
//!
//! On unified memory every launch whose weights are known renders a static
//! pool of the weights, the KV cache, the state (sized here, or fixed by the
//! arguments), an MTP draft's own embedding and LM head ([`CheckpointDraft`])
//! and [`STATIC_OVERHEAD_BYTES`], taken from the margin and never above the
//! request, whether or not Keystone sized the pools.

use std::path::Path;

use keystone_domain::launch::{
    MemoryRequest, SglangLaunchSettings, MAX_REQUESTS_PER_DEPLOYMENT, SGLANG_HYBRID_DEFAULT_RUNNING,
};
use serde_json::Value;

use super::{dtype_bytes, positive, read_model_config, KvShape};
use crate::engine_policy::{matches_name, parse_options, Engine};

mod inkling;
pub use inkling::{InklingAllocation, InklingDraftFacts, InklingLoopFacts, InklingPool};
/// State slots SGLang 0.5.20 and 0.5.21 keep per running request on a
/// hybrid model with the radix cache, overlap scheduling and the extra
/// state buffer on (their defaults): 3 plus 2 ping-pong slots. Every other
/// mode keeps fewer, so this is an upper bound. Found live on 2026-10-03:
/// "max_mamba_cache_size=14, 5 state slots per request".
pub const STATE_SLOTS_PER_REQUEST: u64 = 5;

/// What SGLang charges against its static pool besides the weights as they
/// sit on disk and its pools: the weights as loaded (repacked or padded),
/// the memory its process takes while it loads them (on unified memory its
/// baseline is `MemAvailable`, so CPU-side growth counts too), workspaces,
/// the multimodal cache, and the fraction's shortfall from SGLang taking it of
/// the memory free after its own start rather than of Keystone's baseline.
/// SGLang 0.5.21 (`_profile_available_bytes`) charges all of it against
/// `mem_fraction_static` × its baseline before the KV pool gets any.
///
/// Measured on GB10 (ADR 0014, note on amendment A14): Qwen3.8-27B NVFP4
/// and DFlash2 held 356793 of 399457 KV tokens, 1.7 GiB short (2026-10-03);
/// with 2 GiB, Qwen3.6-35B-A3B NVFP4 held 141100 of 157286 tokens, 2.2 GiB
/// in all (2026-10-07); Gemma 4 26B-A4B NVFP4 took about 2.9 GiB beside
/// 17.5 GiB of weights on disk (2026-10-07). gpt-oss-20b (MXFP4) takes about
/// 5.4 GiB, which no flat term covers: its recipes state the request. The
/// smallest whole GiB above the NVFP4 measurements.
pub const STATIC_OVERHEAD_BYTES: u64 = 3 << 30;

/// What the fraction rendered for a discrete GPU carries beyond the static
/// pool when Keystone caps SGLang's pools (ADR 0014, note on amendment A14).
/// SGLang 0.5.21 sizes its pools from `mem_fraction_static` times the GPU
/// memory free when it starts (`_profile_available_bytes`: after its own CUDA
/// context, without the driver's reserve or other processes' memory), less
/// what it allocates after that baseline besides the weights (100 MiB of
/// multimodal cache, `SGLANG_VLM_CACHE_SIZE_MB`); Keystone renders the fraction
/// against the card's total. Found live 2026-10-04 (FrogNano-4B BF16, a 16 GB
/// laptop GPU): 15.24 GiB free at SGLang's baseline of a 15.99 GiB card, so
/// its pools were 0.65 GiB short and it held 42778 of 63935 KV tokens. The
/// allowance only lets SGLang's profile reach the pools Keystone passes: with
/// `--max-total-tokens` and the state slots fixed, it allocates no more.
pub const DISCRETE_BASELINE_ALLOWANCE_BYTES: i64 = 1 << 30;

/// What Keystone tells SGLang about its pools; `None` leaves a setting as the
/// deployment (or the engine) has it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SglangPool {
    /// `--max-total-tokens`: the KV pool in tokens.
    pub max_total_tokens: Option<u32>,
    /// `--max-running-requests`, when Keystone sized the state pool for it.
    pub max_running_requests: Option<u32>,
    /// `--max-mamba-cache-size`: the recurrent-state pool in slots.
    pub max_mamba_cache_size: Option<u32>,
    /// The running requests, when the state that fits holds fewer than the
    /// deployment's count (or Keystone's in-flight bound).
    pub running_limit: Option<u32>,
    /// The static pool (`--mem-fraction-static` share) a unified launch
    /// renders: weights, KV cache, the state Keystone sized or the arguments
    /// fixed, and [`STATIC_OVERHEAD_BYTES`], taken from the margin. `None`
    /// (a discrete device, or unknown weights) keeps [`static_pool_bytes`].
    pub static_bytes: Option<i64>,
    /// Why a pool is left to SGLang, or how it was sized.
    pub reason: Option<String>,
    /// [`DISCRETE_BASELINE_ALLOWANCE_BYTES`], when the launch is on a
    /// discrete device and its pools are fixed: the KV pool in tokens and, on
    /// a hybrid model, the state pool in slots.
    pub static_allowance: Option<i64>,
    /// Physical allocation facts, retained from the pool calculation. Unknown
    /// layouts are `None`, rather than a dense-model zero (SPEC §17).
    pub kv_bytes_per_token: Option<u64>,
    pub recurrent_slots: Option<u64>,
    pub recurrent_bytes: Option<u64>,
    pub speculative_scratch_bytes: Option<u64>,
    /// ADR 0014 A26: visit-cache geometry and physical allocations, kept
    /// separate from dense/hybrid per-token approximations.
    pub looped: Option<InklingPool>,
}

/// ADR 0014 §5: SGLang's static pool and the margin left outside it. A
/// discrete device's margin is a tenth of the weights share (discrete GPU
/// design §3, §6); unified memory keeps the recorded margin (ADR 0014
/// amendment A18). An explicit request
/// smaller than KV plus margin (a declared `resources:` Ready phase) gives the
/// static pool the declared KV cache, and never more than the whole request.
pub fn static_pool_bytes(memory: &MemoryRequest) -> (i64, i64) {
    let margin = match memory.device_total_bytes {
        Some(_) => (memory.request_bytes - memory.kv_cache_bytes) / 11,
        None => memory.margin_bytes,
    };
    let static_bytes = (memory.request_bytes - margin)
        .max(memory.kv_cache_bytes)
        .min(memory.request_bytes);
    (margin, static_bytes)
}

/// A gated-delta-net hybrid as SGLang lays it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GatedDeltaHybrid {
    attention_layers: u64,
    /// One request's recurrent state across every linear-attention layer.
    state_bytes: u64,
    /// One record of a request's ReplaySSM spec-verify ring across every
    /// linear-attention layer (`replayssm_ring_bytes_per_req` for one record).
    replay_record_bytes: u64,
    /// One column of a request's speculative conv window across every
    /// linear-attention layer.
    conv_column_bytes: u64,
    conv_kernel: u64,
}

impl GatedDeltaHybrid {
    /// What SGLang 0.5.20 and 0.5.21 keep beside the slots for each running
    /// request plus one: with speculative decoding, one intermediate state per
    /// draft token; under `--enable-linear-replayssm-spec` (`ring` records)
    /// none, but the ReplaySSM ring and, with speculative decoding, the
    /// deduplicated conv window of `draft tokens + kernel - 2` columns
    /// (`MambaPool.__init__`, `_allocate_deduplicated_conv_window`; SGLang
    /// refuses the flag for a tree draft, whose windows are not deduplicated).
    fn scratch_bytes(&self, draft_tokens: u64, ring: Option<u64>) -> Option<u64> {
        let Some(records) = ring else {
            return draft_tokens.checked_mul(self.state_bytes);
        };
        let windows = if draft_tokens > 0 {
            (draft_tokens + self.conv_kernel - 2).checked_mul(self.conv_column_bytes)?
        } else {
            0
        };
        records
            .checked_mul(self.replay_record_bytes)?
            .checked_add(windows)
    }
}

fn text_config(config: &Value) -> &Value {
    match config.get("text_config") {
        Some(text) if text.is_object() && config.get("num_hidden_layers").is_none() => text,
        _ => config,
    }
}

/// The full-attention layer count of a gated-delta-net hybrid
/// (`layer_types` of `full_attention` and `linear_attention` only).
pub(super) fn gated_delta_attention_layers(config: &Value) -> Option<u64> {
    let types = text_config(config).get("layer_types")?.as_array()?;
    let count = |kind: &str| types.iter().filter(|t| t.as_str() == Some(kind)).count() as u64;
    let (attention, recurrent) = (count("full_attention"), count("linear_attention"));
    (attention > 0 && recurrent > 0 && attention + recurrent == types.len() as u64)
        .then_some(attention)
}

/// SGLang's state per request (`Mamba2CacheParams.mamba_cache_per_req`):
/// per linear-attention layer, a bfloat16 convolution state of
/// `kernel - 1` positions and a temporal state in `mamba_ssm_dtype`
/// ([`ssm_dtype`] of the launch `args`, else the configuration's, else
/// float32).
fn gated_delta_hybrid(config: &Value, args: &[String]) -> Option<GatedDeltaHybrid> {
    let attention_layers = gated_delta_attention_layers(config)?;
    let text = text_config(config);
    let types = text.get("layer_types")?.as_array()?;
    let recurrent = types.len() as u64 - attention_layers;
    let key_heads = positive(text, "linear_num_key_heads")?;
    let key_dim = positive(text, "linear_key_head_dim")?;
    let value_heads = positive(text, "linear_num_value_heads")?;
    let value_dim = positive(text, "linear_value_head_dim")?;
    let kernel = positive(text, "linear_conv_kernel_dim")?;
    let named = ssm_dtype(args);
    let ssm = match named
        .as_deref()
        .or_else(|| text.get("mamba_ssm_dtype").and_then(Value::as_str))
    {
        Some(name) => dtype_bytes(name)?,
        None => 4,
    };
    let conv_dim = key_heads * key_dim * 2 + value_heads * value_dim;
    let conv = conv_dim
        .checked_mul(kernel.checked_sub(1)?)?
        .checked_mul(2)?;
    let temporal = value_heads
        .checked_mul(key_dim)?
        .checked_mul(value_dim)?
        .checked_mul(ssm)?;
    // `replayssm_ring_bytes_per_req` for a gated-delta-net layer with a
    // bfloat16 conv dtype: compact d and normalized k with their low parts
    // (2 + 2 bytes each) and a float32 scalar gate per value head.
    let record = value_heads
        .checked_mul(value_dim)?
        .checked_add(key_heads.checked_mul(key_dim)?)?
        .checked_add(value_heads)?
        .checked_mul(4)?;
    Some(GatedDeltaHybrid {
        attention_layers,
        state_bytes: recurrent.checked_mul(conv.checked_add(temporal)?)?,
        replay_record_bytes: recurrent.checked_mul(record)?,
        conv_column_bytes: recurrent.checked_mul(conv_dim.checked_mul(2)?)?,
        conv_kernel: kernel,
    })
}

/// SGLang 0.5.20 and 0.5.21's `--enable-linear-replayssm-spec`
/// (`arg_groups/fields/exec_.py`), a `store_true` flag.
const REPLAYSSM_SPEC: &str = "--enable-linear-replayssm-spec";

/// Its sibling `--enable-linear-replayssm` (the decode ring), which an exact
/// match selects over the longer flag in SGLang's parser.
const REPLAYSSM_DECODE: &str = "--enable-linear-replayssm";

/// `--linear-replayssm-cache-len`'s default in SGLang 0.5.20 and 0.5.21.
const REPLAYSSM_CACHE_LEN: u64 = 16;

/// The ReplaySSM spec-verify ring length when the arguments turn
/// `--enable-linear-replayssm-spec` on (abbreviations included, but no
/// abbreviation of the decode flag); `None` when they do not. The flag takes
/// no value: SGLang's parser refuses `=value`, so such a launch never runs.
fn replayssm_ring(args: &[String]) -> Option<u64> {
    let on = parse_options(args).ok()?.iter().any(|parsed| {
        parsed.value.is_none()
            && parsed.name.len() > REPLAYSSM_DECODE.len()
            && matches_name(&parsed.name, REPLAYSSM_SPEC)
    });
    on.then(|| {
        option_value(args, "--linear-replayssm-cache-len")
            .1
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(REPLAYSSM_CACHE_LEN)
    })
}

/// The temporal state's dtype the arguments give SGLang:
/// `--mamba-ssm-dtype`, else float32 under `--enable-linear-replayssm-spec`
/// (SGLang 0.5.20 and 0.5.21 declare it in `handle_linear_attn_backend`,
/// ahead of the checkpoint's), else none.
fn ssm_dtype(args: &[String]) -> Option<String> {
    option_value(args, "--mamba-ssm-dtype")
        .1
        .or_else(|| replayssm_ring(args).map(|_| "float32".to_owned()))
}

/// The last value the arguments give `option` (abbreviations included), and
/// whether they name it at all.
fn option_value(args: &[String], option: &str) -> (bool, Option<String>) {
    let Ok(options) = parse_options(args) else {
        return (false, None);
    };
    let mut named = false;
    let mut value = None;
    for parsed in options {
        if matches_name(&parsed.name, option) {
            named = true;
            value = parsed.value;
        }
    }
    (named, value)
}

/// The width of one cached KV element on SGLang: the KV dtype, else the
/// deployment's dtype, else the checkpoint's.
fn kv_element(settings: &SglangLaunchSettings, shape: &KvShape) -> Result<u64, String> {
    let common = &settings.common;
    for (name, value) in [
        ("KV cache dtype", &common.kv_cache_dtype),
        ("dtype", &common.dtype),
    ] {
        if let Some(value) = value.as_deref().filter(|v| !v.eq_ignore_ascii_case("auto")) {
            return dtype_bytes(value).ok_or_else(|| format!("unknown {name} `{value}`"));
        }
    }
    shape
        .model_dtype_bytes
        .ok_or_else(|| "the model configuration names no dtype".into())
}

fn left_to_sglang(reason: impl Into<String>) -> SglangPool {
    SglangPool {
        reason: Some(format!("{}{LEFT_TO_SGLANG}", reason.into())),
        ..SglangPool::default()
    }
}

/// The recurrent state SGLang reserves for `running` requests of `state`
/// bytes each: the slots plus a padding slot, and `scratch` bytes (what
/// speculative decoding or ReplaySSM keeps, [`GatedDeltaHybrid::scratch_bytes`])
/// for each running request plus one.
fn state_bytes(running: u64, state: u64, scratch: u64) -> Option<u64> {
    running
        .checked_mul(STATE_SLOTS_PER_REQUEST)?
        .checked_add(1)?
        .checked_mul(state)?
        .checked_add(running.checked_add(1)?.checked_mul(scratch)?)
}

/// The width of one cached KV element of a draft model on SGLang:
/// `--speculative-draft-kv-cache-dtype`, else as the target's ([`kv_element`]).
fn draft_kv_element(
    settings: &SglangLaunchSettings,
    args: &[String],
    shape: &KvShape,
) -> Result<u64, String> {
    match option_value(args, "--speculative-draft-kv-cache-dtype").1 {
        Some(name) if !name.eq_ignore_ascii_case("auto") => {
            dtype_bytes(&name).ok_or_else(|| format!("unknown draft KV cache dtype `{name}`"))
        }
        _ => kv_element(settings, shape),
    }
}

/// What SGLang 0.5.20 and 0.5.21 keep for a gated-delta-net hybrid's own
/// multi-token-prediction head when EAGLE drafts with it (`EAGLE`, `EAGLE3`,
/// or `NEXTN`, its alias, and no `--speculative-draft-model-path`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CheckpointDraft {
    /// The draft worker's KV pool per token: one full-attention layer at the
    /// target's geometry (`_build_hybrid_linear_kv_pool`, layer `[0]`), for
    /// the target's token count (`memory_pool_config`). The target's profile
    /// does not count it: its `eagle_draft_num_layers` comes from the target
    /// configuration, which names no `num_nextn_predict_layers`.
    kv_per_token: u64,
    /// The draft's own embedding and LM head (`Qwen3_5ForCausalLMMTP`), in the
    /// model dtype. The draft worker loads them before the target's profile
    /// (`init_target_memory_pool`), which charges them against the static
    /// pool, and frees them for the target's when its pool exists
    /// (`init_lm_head`). The MTP layer itself is in the checkpoint's weights.
    resident: u64,
}

/// The checkpoint's MTP draft the arguments run, if any (see
/// [`CheckpointDraft`]); `Err` when its KV element is unknown.
fn checkpoint_draft(
    settings: &SglangLaunchSettings,
    config: &Value,
    args: &[String],
) -> Result<Option<CheckpointDraft>, String> {
    let eagle = option_value(args, "--speculative-algorithm")
        .1
        .is_some_and(|name| {
            ["EAGLE", "EAGLE3", "NEXTN"]
                .iter()
                .any(|eagle| name.eq_ignore_ascii_case(eagle))
        });
    if !eagle
        || option_value(args, "--speculative-draft-model-path").0
        || gated_delta_attention_layers(config).is_none()
    {
        return Ok(None);
    }
    let text = text_config(config);
    let heads = ["mtp_num_hidden_layers", "num_nextn_predict_layers"]
        .iter()
        .any(|key| positive(text, key).is_some());
    let (true, Some(vocab), Some(hidden), Ok(shape)) = (
        heads,
        positive(text, "vocab_size"),
        positive(text, "hidden_size"),
        KvShape::from_config(config),
    ) else {
        return Ok(None);
    };
    let element = draft_kv_element(settings, args, &shape)?;
    let width = match settings
        .common
        .dtype
        .as_deref()
        .filter(|name| !name.eq_ignore_ascii_case("auto"))
    {
        Some(name) => dtype_bytes(name).ok_or_else(|| format!("unknown dtype `{name}`"))?,
        None => shape
            .model_dtype_bytes
            .ok_or("the model configuration names no dtype")?,
    };
    let tied = [text, config]
        .iter()
        .find_map(|config| config.get("tie_word_embeddings").and_then(Value::as_bool))
        .unwrap_or(false);
    let tables = if tied { 1 } else { 2 };
    Ok(Some(CheckpointDraft {
        kv_per_token: 2 * shape.kv_heads * shape.head_dim * element,
        resident: vocab.saturating_mul(hidden).saturating_mul(width) * tables,
    }))
}

/// SGLang's pools for `settings`, from the checkpoint configuration (and the
/// draft model's) at `checkpoint_root`. `Err` is a refusal: the state the
/// running requests need does not fit the memory request.
pub fn sglang_pool(
    settings: &SglangLaunchSettings,
    profile_args: &[String],
    config: Result<&Value, String>,
    draft: Option<Result<&Value, &str>>,
) -> Result<SglangPool, String> {
    let hybrid = config
        .as_ref()
        .ok()
        .is_some_and(|config| gated_delta_attention_layers(config).is_some());
    let args: Vec<String> = profile_args
        .iter()
        .chain(&settings.extra_args)
        .cloned()
        .collect();
    // ADR 0014 A25–A26: even public pool sizing must validate looped shares.
    if settings.memory.share.is_some() {
        return match config {
            Ok(config) if inkling::is_looped(config) => {
                inkling::engine_sized_pool(settings, &args, config, draft)
            }
            _ => Ok(left_to_sglang(
                "fixed memory share: native KV/state capacity is unknown until startup",
            )),
        };
    }
    let fixed_state = config
        .as_ref()
        .ok()
        .map_or(0, |config| argument_state(settings, config, &args));
    // The checkpoint's MTP draft tables sit in the static pool at SGLang's
    // profile whoever sizes the state (found live 2026-10-14, see
    // [`CheckpointDraft`]).
    let draft_tables = match (&config, &draft) {
        (Ok(config), None) => checkpoint_draft(settings, config, &args)
            .ok()
            .flatten()
            .map_or(0, |draft| draft.resident),
        _ => 0,
    };
    let mut pool = sized_pool(settings, profile_args, config, draft)?;
    if fixed_state > 0 {
        fixed_state_fits(settings, &args, fixed_state, draft_tables)?;
    }
    // ADR 0014, note on amendment A14: SGLang 0.5.21 charges the weights as
    // loaded and its own allocations against the static pool before any KV
    // pool (`_profile_available_bytes`), whether Keystone fixed the pools or
    // left them to SGLang. Found in the catalog runs on GB10 (2026-10-07):
    // sliding-window models (gpt-oss-20b, Gemma 4 26B-A4B) and a hybrid whose
    // arguments set `--max-mamba-cache-size` (Qwen3.6-35B-A3B) had a static
    // pool of exactly weights and KV cache, and SGLang refused to start with
    // a KV cache of 2 GiB or less ("Loaded weights leave no GPU memory for
    // the KV cache").
    if pool.static_bytes.is_none() {
        pool.static_bytes =
            grown_static(&settings.memory, fixed_state.saturating_add(draft_tables));
    }
    // Note on amendment A14: the fraction lets SGLang's profile reach pools
    // it cannot exceed. A pool left to SGLang's own sizing gets none, so
    // SGLang never takes more than the grant.
    let modelled = !pool
        .reason
        .as_deref()
        .is_some_and(|reason| reason.ends_with(LEFT_TO_SGLANG));
    let kv_fixed = pool.max_total_tokens.is_some() || settings.max_total_tokens.is_some();
    let state_fixed = !hybrid
        || pool.max_mamba_cache_size.is_some()
        || option_value(&args, "--max-mamba-cache-size").0;
    if settings.memory.device_total_bytes.is_some() && modelled && kv_fixed && state_fixed {
        pool.static_allowance = Some(DISCRETE_BASELINE_ALLOWANCE_BYTES);
    }
    Ok(pool)
}

/// Owner decision 2026-10-14 (AGENTS.md: uncertainty retains accounting): a
/// declared memory request whose static pool cannot hold the state the
/// arguments fix (`--max-mamba-cache-size`) beside the weights (with an MTP
/// draft's tables), the KV cache and, on unified memory,
/// [`STATIC_OVERHEAD_BYTES`], with the family's margin outside it, is refused
/// with the smallest whole-GiB request that holds them. A derived request keeps
/// taking what it lacks from its margin, and an unknown weight size refuses
/// nothing. Found live 2026-10-15: the refusal leads with the request to
/// raise to, then gives its figures, so a reader that bounds the reason
/// (status keeps 512 bytes) cuts the figures, never the request.
fn fixed_state_fits(
    settings: &SglangLaunchSettings,
    args: &[String],
    state: u64,
    draft_tables: u64,
) -> Result<(), String> {
    let memory = &settings.memory;
    let Some(weights) = memory.weights_bytes.and_then(|w| u64::try_from(w).ok()) else {
        return Ok(());
    };
    if derived_request(settings, weights) {
        return Ok(());
    }
    let kv = u64::try_from(memory.kv_cache_bytes).unwrap_or(0);
    let overhead = match memory.device_total_bytes {
        Some(_) => 0,
        None => STATIC_OVERHEAD_BYTES,
    };
    let held = weights.saturating_add(draft_tables).saturating_add(kv);
    let needed = state.saturating_add(overhead);
    let (margin, static_bytes) = static_pool_bytes(memory);
    if u64::try_from(static_bytes).unwrap_or(0) >= held.saturating_add(needed) {
        return Ok(());
    }
    let named = smallest_request(memory, held, needed)
        .and_then(|mib| {
            let gib = mib.checked_add(1023)? / 1024;
            Some(format!(
                "to \"{gib}GiB\" ({} bytes)",
                gib.checked_mul(1 << 30)?
            ))
        })
        .unwrap_or_else(|| "beyond what Keystone can express".into());
    let slots = option_value(args, "--max-mamba-cache-size")
        .1
        .unwrap_or_default();
    Err(format!(
        "raise engine_config.memory.request {named}, keeping memory.kv_cache at {kv} bytes: \
         SGLang's static pool holds {weights} bytes of weights{}, the {kv}-byte KV cache, \
         {state} bytes of recurrent state for the {slots} slots `--max-mamba-cache-size` \
         fixes{}, and {overhead} bytes of SGLang's own allocations, {} bytes in all; with the \
         {margin}-byte margin outside it that is more than the {}-byte memory request",
        if draft_tables > 0 {
            format!(", the MTP draft's {draft_tables}-byte embedding and LM head")
        } else {
            String::new()
        },
        if option_value(args, "--speculative-algorithm").0 {
            " (with its speculative decoding scratch)"
        } else {
            ""
        },
        held.saturating_add(needed),
        memory.request_bytes,
    ))
}

/// The recurrent state SGLang 0.5.21 reserves for the slots the arguments
/// fix on a gated-delta-net hybrid (`--max-mamba-cache-size`,
/// `_handle_max_mamba_cache`): the slots plus a padding slot and
/// [`GatedDeltaHybrid::scratch_bytes`] for each request it runs plus one.
/// It runs at most the deployment's count; the intermediate states are
/// charged for no more than the slots (`capped_reqs`), the ReplaySSM ring
/// for the count as it is (`replay_req_slots`). Zero for any other model,
/// or when SGLang sizes the state itself.
fn argument_state_parts(
    settings: &SglangLaunchSettings,
    config: &Value,
    args: &[String],
) -> Option<(u64, u64, u64)> {
    let hybrid = gated_delta_hybrid(config, args)?;
    let slots = option_value(args, "--max-mamba-cache-size")
        .1?
        .parse::<u64>()
        .ok()?;
    let draft_tokens = if option_value(args, "--speculative-algorithm").0 {
        option_value(args, "--speculative-num-draft-tokens")
            .1
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0)
    } else {
        0
    };
    let ring = replayssm_ring(args);
    let declared = settings.common.max_concurrent_requests.map(u64::from);
    let running = match ring {
        Some(_) => declared.unwrap_or(slots),
        None => declared.map_or(slots, |running| running.min(slots)),
    };
    let scratch = hybrid.scratch_bytes(draft_tokens, ring).unwrap_or(u64::MAX);
    Some((
        slots,
        slots.saturating_add(1).saturating_mul(hybrid.state_bytes),
        running.saturating_add(1).saturating_mul(scratch),
    ))
}

fn argument_state(settings: &SglangLaunchSettings, config: &Value, args: &[String]) -> u64 {
    argument_state_parts(settings, config, args)
        .map_or(0, |(_, state, scratch)| state.saturating_add(scratch))
}

const LEFT_TO_SGLANG: &str = "; SGLang sizes its pools itself";

fn sized_pool(
    settings: &SglangLaunchSettings,
    profile_args: &[String],
    config: Result<&Value, String>,
    draft: Option<Result<&Value, &str>>,
) -> Result<SglangPool, String> {
    let config = match config {
        Ok(config) => config,
        Err(reason) => return Ok(left_to_sglang(reason)),
    };
    let args: Vec<String> = profile_args
        .iter()
        .chain(&settings.extra_args)
        .cloned()
        .collect();
    if inkling::is_looped(config) {
        return inkling::sized_pool(settings, &args, config, draft);
    }
    let shape = match KvShape::from_config(config) {
        Ok(shape) => shape,
        Err(reason) => return Ok(left_to_sglang(reason)),
    };
    let element = match kv_element(settings, &shape) {
        Ok(element) => element,
        Err(reason) => return Ok(left_to_sglang(reason)),
    };
    let hybrid = gated_delta_hybrid(config, &args);
    let target = match (hybrid, shape.approximation) {
        (Some(hybrid), _) => {
            2 * shape.kv_heads * shape.head_dim * element * hybrid.attention_layers
        }
        (None, None) => match shape.bytes_per_token(element) {
            Some(bytes) => bytes,
            None => return Ok(left_to_sglang("the KV bytes per token overflow")),
        },
        (None, Some(approximation)) => return Ok(left_to_sglang(approximation)),
    };
    // Amendment A9: the draft model's KV layers share the pool. SGLang counts
    // every draft layer as full attention (`dflash_draft_cell_size_per_token`)
    // in the deployment's KV dtype, or `--speculative-draft-kv-cache-dtype`.
    // Without a separate draft model, an EAGLE draft from the checkpoint's own
    // MTP head keeps one layer's KV beside the target's, and its embedding and
    // LM head in the static pool (found live 2026-10-14, [`CheckpointDraft`]).
    let (draft_bytes, draft_tables) = match draft {
        None => match checkpoint_draft(settings, config, &args) {
            Ok(draft) => draft.map_or((0, 0), |draft| (draft.kv_per_token, draft.resident)),
            Err(reason) => return Ok(left_to_sglang(format!("the draft model: {reason}"))),
        },
        Some(Err(reason)) => return Ok(left_to_sglang(format!("the draft model: {reason}"))),
        Some(Ok(draft)) => {
            let draft = match KvShape::from_config(draft) {
                Ok(draft) => draft,
                Err(reason) => return Ok(left_to_sglang(format!("the draft model: {reason}"))),
            };
            let element = draft_kv_element(settings, &args, &draft);
            match element.map(|element| draft.bytes_per_token(element)) {
                Ok(Some(bytes)) => (bytes, 0),
                Ok(None) => return Ok(left_to_sglang("the draft model's KV bytes overflow")),
                Err(reason) => return Ok(left_to_sglang(format!("the draft model: {reason}"))),
            }
        }
    };
    let per_token = target.saturating_add(draft_bytes);
    let memory = &settings.memory;
    let kv = u64::try_from(memory.kv_cache_bytes).unwrap_or(0);
    let mut pool = SglangPool {
        kv_bytes_per_token: Some(per_token),
        ..SglangPool::default()
    };
    // A declared `max_total_tokens` is the deployment's own KV pool.
    if settings.max_total_tokens.is_none() {
        let tokens = kv / per_token.max(1);
        if tokens == 0 {
            return Ok(left_to_sglang(format!(
                "the KV cache of {kv} bytes holds no token at {per_token} bytes per token"
            )));
        }
        pool.max_total_tokens = Some(u32::try_from(tokens.min(i32::MAX as u64)).unwrap_or(0));
    }
    let Some(hybrid) = hybrid else {
        pool.recurrent_slots = Some(0);
        pool.recurrent_bytes = Some(0);
        pool.speculative_scratch_bytes = Some(0);
        pool.static_bytes = grown_static(memory, 0);
        return Ok(pool);
    };
    // The deployment's (or the installation's) arguments own the state pool
    // when they size it; Keystone then passes nothing for it.
    for option in ["--max-mamba-cache-size", "--mamba-full-memory-ratio"] {
        if option_value(&args, option).0 {
            if let Some((slots, state, scratch)) = argument_state_parts(settings, config, &args) {
                pool.recurrent_slots = Some(slots);
                pool.recurrent_bytes = Some(state);
                pool.speculative_scratch_bytes = Some(scratch);
            }
            pool.reason = Some(format!("the arguments set `{option}`"));
            return Ok(pool);
        }
    }
    let draft_tokens = if option_value(&args, "--speculative-algorithm").0 {
        match option_value(&args, "--speculative-num-draft-tokens")
            .1
            .and_then(|value| value.parse::<u64>().ok())
        {
            Some(tokens) => tokens,
            None => {
                pool.reason = Some(
                    "speculative decoding without `--speculative-num-draft-tokens`: SGLang \
                     sizes the recurrent-state pool itself"
                        .into(),
                );
                return Ok(pool);
            }
        }
    } else {
        0
    };
    let declared = settings.common.max_concurrent_requests;
    let Some(weights) = memory.weights_bytes.and_then(|w| u64::try_from(w).ok()) else {
        // Without the weights the room is unknown: size the state for the
        // declared requests only, and let SGLang check it.
        if let Some(running) = declared {
            pool.max_mamba_cache_size = state_slots(running);
            pool.recurrent_slots = Some(u64::from(running) * STATE_SLOTS_PER_REQUEST);
            pool.recurrent_bytes = Some(
                (u64::from(running) * STATE_SLOTS_PER_REQUEST + 1)
                    .saturating_mul(hybrid.state_bytes),
            );
            pool.speculative_scratch_bytes = Some(
                (u64::from(running) + 1).saturating_mul(
                    hybrid
                        .scratch_bytes(draft_tokens, replayssm_ring(&args))
                        .unwrap_or(u64::MAX),
                ),
            );
        }
        pool.reason = Some("the checkpoint's weight size is not known".into());
        return Ok(pool);
    };
    let (margin, static_bytes) = static_pool_bytes(memory);
    let ring = replayssm_ring(&args);
    let scratch = hybrid.scratch_bytes(draft_tokens, ring).unwrap_or(u64::MAX);
    let need = |running: u32| state_bytes(u64::from(running), hybrid.state_bytes, scratch);
    // Owner decision 2026-10-03: a request Keystone derived (weights + KV +
    // margin) fits what it can, the state taking up to half of the margin on
    // unified memory; the other half stays for SGLang's runtime outside its
    // static pool. An explicit request is strict.
    let derived = derived_request(settings, weights);
    // Amendment A16: a derived request holds the state it reserved. On a
    // discrete device the static pool (the request less a tenth of its
    // weights share) may fall short of it by the whole-percent rounding.
    let reserved = if derived {
        memory
            .state_bytes
            .and_then(|bytes| u64::try_from(bytes).ok())
            .unwrap_or(0)
    } else {
        0
    };
    // The weights, and the draft's tables while SGLang profiles.
    let held = weights.saturating_add(draft_tables);
    let room = u64::try_from(static_bytes)
        .unwrap_or(0)
        .saturating_sub(held.saturating_add(kv))
        .max(reserved);
    let discrete = memory.device_total_bytes.is_some();
    // Amendment A16: a request that holds its state lends nothing more.
    let lends = derived && reserved == 0;
    let borrowable = if lends && !discrete {
        u64::try_from(margin / 2).unwrap_or(0)
    } else {
        0
    };
    // Found live 2026-10-04 (FrogNano-4B BF16, a 16 GB discrete GPU): a
    // derived discrete request's static pool is exactly the weights and the
    // KV cache, and its margin lends nothing, so every hybrid deployment was
    // refused. Keystone chose that KV cache too: the state takes up to half of
    // it, and the KV pool (and the fitted context) holds what is left. A
    // declared `max_total_tokens` is the deployment's own pool and keeps it.
    let from_kv = if lends && discrete && settings.max_total_tokens.is_none() {
        kv / 2
    } else {
        0
    };
    let available = room + borrowable + from_kv;
    let fits = |running: u32| need(running).is_some_and(|bytes| bytes <= available);
    let bound = declared.unwrap_or(SGLANG_HYBRID_DEFAULT_RUNNING);
    let largest = (1..=bound).rev().find(|running| fits(*running));
    let running = match (largest, declared) {
        (Some(running), Some(declared)) if running == declared || derived => running,
        (Some(running), None) => running,
        _ => {
            // An explicit request names the declared count; otherwise the
            // one request that does not fit.
            let running = match declared {
                Some(declared) if !derived => declared,
                _ => 1,
            };
            let needed = need(running).unwrap_or(u64::MAX);
            // Found live 2026-10-04: the request named is the smallest whole
            // MiB this same check accepts for an explicit request, with the
            // KV cache as it is: SGLang's margin stays outside the static pool.
            // Found live 2026-10-15: it leads, so a bounded reason keeps it.
            let named = smallest_request(memory, held.saturating_add(kv), needed)
                .map(|mib| format!("to \"{mib}MiB\" ({} bytes)", mib << 20))
                .unwrap_or_else(|| "beyond what Keystone can express".into());
            return Err(format!(
                "raise engine_config.memory.request {named}, keeping memory.kv_cache at {kv} \
                 bytes{}: SGLang keeps {needed} bytes of recurrent state for {running} running \
                 request{} of this hybrid model ({} state slots of {} bytes{}), beside {held} \
                 bytes of weights{} and the {kv}-byte KV cache, and the memory request leaves \
                 {} bytes for it",
                if running > 1 {
                    " (or lower max_concurrent_requests)"
                } else {
                    ""
                },
                if running == 1 { "" } else { "s" },
                u64::from(running) * STATE_SLOTS_PER_REQUEST + 1,
                hybrid.state_bytes,
                match (ring, scratch) {
                    (_, 0) => String::new(),
                    (Some(_), _) => format!(
                        " and {} ReplaySSM scratch sets of {scratch} bytes",
                        u64::from(running) + 1
                    ),
                    (None, _) => format!(
                        " and {} draft-token states",
                        (u64::from(running) + 1) * draft_tokens
                    ),
                },
                if draft_tables > 0 {
                    format!(" (the MTP draft's {draft_tables}-byte embedding and LM head included)")
                } else {
                    String::new()
                },
                available,
            ));
        }
    };
    pool.max_mamba_cache_size = state_slots(running);
    pool.recurrent_slots = Some(u64::from(running) * STATE_SLOTS_PER_REQUEST);
    pool.recurrent_bytes =
        Some((u64::from(running) * STATE_SLOTS_PER_REQUEST + 1).saturating_mul(hybrid.state_bytes));
    pool.speculative_scratch_bytes = Some((u64::from(running) + 1).saturating_mul(scratch));
    let taken = need(running).unwrap_or(0).saturating_sub(room + borrowable);
    if from_kv > 0 && taken > 0 {
        let tokens = (kv - taken.min(kv)) / per_token.max(1);
        pool.max_total_tokens = Some(u32::try_from(tokens.min(i32::MAX as u64)).unwrap_or(0));
    }
    if declared != Some(running) {
        pool.max_running_requests = Some(running);
    }
    // Status names the limit below what the router admits: the declared
    // count, or its in-flight bound.
    if running < declared.unwrap_or(MAX_REQUESTS_PER_DEPLOYMENT) {
        pool.running_limit = Some(running);
    }
    pool.static_bytes = grown_static(
        memory,
        need(running).unwrap_or(0).saturating_add(draft_tables),
    );
    pool.reason = Some(format!(
        "hybrid model: recurrent state for {running} running request{} sized {}",
        if running == 1 { "" } else { "s" },
        if from_kv > 0 && taken > 0 {
            "out of the KV cache"
        } else {
            "beside the KV cache"
        }
    ));
    Ok(pool)
}

/// The static pool that holds the weights, the KV cache, `state` and
/// [`STATIC_OVERHEAD_BYTES`], never below [`static_pool_bytes`] nor above the
/// request. On unified memory only: a discrete device's margin is fixed by
/// its request (discrete GPU design §3), and `None` keeps it.
fn grown_static(memory: &MemoryRequest, state: u64) -> Option<i64> {
    if memory.device_total_bytes.is_some() {
        return None;
    }
    let weights = memory.weights_bytes?;
    let want = i64::try_from(state.checked_add(STATIC_OVERHEAD_BYTES)?)
        .ok()?
        .checked_add(weights)?
        .checked_add(memory.kv_cache_bytes)?;
    Some(
        want.min(memory.request_bytes)
            .max(static_pool_bytes(memory).1),
    )
}

/// The smallest explicit memory request, in whole MiB, whose static pool
/// ([`static_pool_bytes`], the margin outside it) holds `held` bytes of
/// weights and KV cache plus `needed` bytes of state; `None` past `i64`.
fn smallest_request(memory: &MemoryRequest, held: u64, needed: u64) -> Option<i64> {
    let fits = |mib: i64| {
        let mut memory = memory.clone();
        memory.request_bytes = mib.checked_mul(1 << 20)?;
        let (_, static_bytes) = static_pool_bytes(&memory);
        Some(u64::try_from(static_bytes).ok()?.saturating_sub(held) >= needed)
    };
    // The check only grows with the request: a doubling step finds one that
    // fits, and bisection the smallest.
    let mut short = memory.request_bytes >> 20;
    let mut step = 1i64;
    let mut fit = loop {
        let mib = short.checked_add(step)?;
        if fits(mib)? {
            break mib;
        }
        short = mib;
        step = step.checked_mul(2)?;
    };
    while fit - short > 1 {
        let mid = short + (fit - short) / 2;
        if fits(mid)? {
            fit = mid;
        } else {
            short = mid;
        }
    }
    Some(fit)
}

/// The request was derived from the weights: weights + KV + margin, or on a
/// discrete device the weights x 1.10 + KV (discrete GPU design §3), plus the
/// state it reserved (amendment A16), if any.
fn derived_request(settings: &SglangLaunchSettings, weights: u64) -> bool {
    let memory = &settings.memory;
    let derived = i64::try_from(weights).ok().and_then(|weights| {
        derived_request_bytes(
            weights,
            memory.kv_cache_bytes,
            memory.margin_bytes,
            memory.state_bytes.unwrap_or(0),
            memory.device_total_bytes.is_some(),
        )
    });
    settings.provenance.get("memory.request")
        == Some(&keystone_domain::launch::SettingSource::Derived)
        && Some(memory.request_bytes) == derived
}

/// ADR 0014 amendment A16: one request slot of SGLang's recurrent state for
/// the checkpoint at `checkpoint_root` (`config.json`), as a launch with
/// `args` sizes it ([`ssm_dtype`]); `None` for any other shape or an
/// unreadable configuration. The host that measures the checkpoint records
/// it beside the weights, so resolution, which reads no checkpoint file, can
/// size a derived request for the state.
pub fn sglang_state_slot_bytes(checkpoint_root: &Path, args: &[String]) -> Option<i64> {
    let config = read_model_config(checkpoint_root).ok()?;
    if inkling::is_looped(&config) {
        return InklingLoopFacts::from_config(&config)
            .ok()
            .and_then(|layout| i64::try_from(layout.convolution_slot_bytes).ok());
    }
    let hybrid = gated_delta_hybrid(&config, args)?;
    i64::try_from(hybrid.state_bytes)
        .ok()
        .filter(|bytes| *bytes > 0)
}

/// ADR 0014 amendment A16: the state a derived request reserves, for `slot`
/// bytes a slot: that of the most running requests, up to the declared count
/// (or `SGLANG_HYBRID_DEFAULT_RUNNING`), whose request still `fits`. `None` when
/// none fits, when the arguments size the state pool themselves, or with
/// speculative decoding and no draft-token count: the launch then sizes the
/// state as before. Knowing only the slot, it reserves the intermediate
/// states under `--enable-linear-replayssm-spec` too: with speculative
/// decoding on a gated-delta-net hybrid they exceed the ReplaySSM ring at
/// its default length and the conv windows, and the launch, which reads the
/// checkpoint, sizes what SGLang keeps within that reservation.
pub(crate) fn derived_state_reserve(
    slot: u64,
    args: &[String],
    declared: Option<u32>,
    fits: impl Fn(u64) -> bool,
) -> Option<u64> {
    if ["--max-mamba-cache-size", "--mamba-full-memory-ratio"]
        .iter()
        .any(|option| option_value(args, option).0)
    {
        return None;
    }
    let draft_tokens = if option_value(args, "--speculative-algorithm").0 {
        option_value(args, "--speculative-num-draft-tokens")
            .1?
            .parse::<u64>()
            .ok()?
    } else {
        0
    };
    let scratch = draft_tokens.checked_mul(slot)?;
    (1..=declared.unwrap_or(SGLANG_HYBRID_DEFAULT_RUNNING))
        .rev()
        .filter_map(|running| state_bytes(u64::from(running), slot, scratch))
        .find(|bytes| fits(*bytes))
}

/// The memory request Keystone derives for `weights`, the KV cache, the
/// margin and `state` bytes of recurrent state (amendment A16, zero for
/// none): weights + KV + margin + state, or on a discrete device (weights +
/// state) x 1.10 + KV (discrete GPU design §3).
pub(crate) fn derived_request_bytes(
    weights: i64,
    kv: i64,
    margin: i64,
    state: i64,
    discrete: bool,
) -> Option<i64> {
    if discrete {
        (weights.checked_add(state)? / 100)
            .checked_mul(110)?
            .checked_add(kv)
    } else {
        weights
            .checked_add(kv)?
            .checked_add(margin)?
            .checked_add(state)
    }
}

fn state_slots(running: u32) -> Option<u32> {
    u32::try_from(u64::from(running) * STATE_SLOTS_PER_REQUEST).ok()
}

/// Size one launch from one read of the target and drafter configurations.
/// SPEC §§7.5, 8.1–8.2: fitting and rendering consume this same immutable result.
pub fn sglang_sizing_for_launch(
    settings: &SglangLaunchSettings,
    profile_args: &[String],
    checkpoint_root: Option<&Path>,
    draft_root: Option<&Path>,
) -> super::SglangSizing {
    let config = checkpoint_root
        .ok_or_else(|| "the deployment resolves to no checkpoint directory".to_owned())
        .and_then(read_model_config);
    let args: Vec<String> = profile_args
        .iter()
        .chain(&settings.extra_args)
        .cloned()
        .collect();
    let draft_path = checkpoint_root.and_then(|_| {
        draft_root.map(Path::to_path_buf).or_else(|| {
            crate::engine_policy::draft_model_path(Engine::Sglang, &args).map(Into::into)
        })
    });
    let draft = draft_path.as_deref().map(read_model_config);
    // ADR 0014 A25–A26: inspect looped layouts before the native share shortcut.
    if settings.memory.share.is_some() {
        let pool = sglang_pool(
            settings,
            profile_args,
            config.as_ref().map_err(Clone::clone),
            draft
                .as_ref()
                .map(|config| config.as_ref().map_err(String::as_str)),
        );
        return super::sglang_sizing::fixed_share_pool(settings, pool);
    }
    // A revision that declares its request and KV cache is not re-resolved
    // with the measured weights (found live 2026-10-03), so the launch sizes
    // them here, where it reads the checkpoint: the weight files of the
    // checkpoint and of the draft model (amendment A6). A group member's
    // static pool holds its own share of them (ADR 0028 §5), and tables the
    // arguments keep on disk stay out of it but for SGLang's cache of them
    // (amendment A20).
    let mut measured;
    let pool_settings = match (settings.memory.weights_bytes, checkpoint_root) {
        (None, Some(root)) => {
            measured = settings.clone();
            let whole = [Some(root), draft_path.as_deref()]
                .into_iter()
                .flatten()
                .map(weight_file_bytes)
                .sum::<Option<u64>>()
                .and_then(|bytes| i64::try_from(bytes).ok())
                .filter(|bytes| *bytes > 0);
            let cache = crate::engine_policy::disk_table_cache_bytes(Engine::Sglang, &args);
            let (tensor_parallel, pipeline_parallel) =
                settings.memory.member.map_or((1, 1), |member| {
                    (member.tensor_parallel, member.pipeline_parallel)
                });
            let (layout, tables) = if cache.is_some() || settings.memory.member.is_some() {
                crate::checkpoint_layout::read_header_facts(root)
            } else {
                (None, None)
            };
            measured.memory.weights_bytes = whole.and_then(|weights| match cache.zip(tables) {
                Some((cache, tables)) => keystone_domain::disk_tables::disk_table_weights_bytes(
                    weights,
                    layout.as_ref(),
                    &tables,
                    tensor_parallel,
                    pipeline_parallel,
                    cache,
                )
                .map(|(memory, _)| memory),
                None => keystone_domain::member_weights::member_weights_bytes(
                    weights,
                    layout.as_ref(),
                    tensor_parallel,
                    pipeline_parallel,
                ),
            });
            &measured
        }
        _ => settings,
    };
    let pool = sglang_pool(
        pool_settings,
        profile_args,
        config.as_ref().map_err(Clone::clone),
        draft
            .as_ref()
            .map(|config| config.as_ref().map_err(String::as_str)),
    );
    super::sglang_sizing::resolve(
        settings,
        profile_args,
        config.as_ref().map_err(Clone::clone),
        draft
            .as_ref()
            .map(|config| config.as_ref().map_err(String::as_str)),
        pool,
    )
}

/// The weight files a checkpoint directory loads (`.safetensors`, `.bin`,
/// `.pt`, `.pth`, `.gguf`, as the checkpoint measurement counts them), two
/// directory levels deep; `None` when the directory cannot be read.
fn weight_file_bytes(root: &Path) -> Option<u64> {
    fn walk(dir: &Path, depth: u8) -> Option<u64> {
        let mut total = 0u64;
        for entry in std::fs::read_dir(dir).ok()? {
            let path = entry.ok()?.path();
            let metadata = std::fs::metadata(&path).ok()?;
            if metadata.is_dir() {
                if depth > 0 {
                    total = total.checked_add(walk(&path, depth - 1)?)?;
                }
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e, "safetensors" | "bin" | "pt" | "pth" | "gguf"))
            {
                total = total.checked_add(metadata.len())?;
            }
        }
        Some(total)
    }
    walk(root, 1)
}

#[cfg(test)]
mod tests;
