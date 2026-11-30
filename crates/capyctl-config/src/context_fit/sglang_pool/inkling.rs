//! SPEC §§7.2, 7.5, 17 / ADR 0014 A26: Inkling's visit caches are not
//! physical weight layers. Equations below follow SGLang 92e894ef904b;
//! A26 links each source line and the independent allocation-log fixtures.

use serde::Serialize;

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InklingDraftFacts {
    pub layers: u64,
    pub global_layers: u64,
    pub local_layers: u64,
    pub block_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InklingLoopFacts {
    pub physical_layers: u64,
    pub visits: u64,
    pub global_visits: u64,
    pub local_visits: u64,
    pub context_limit: u64,
    pub sliding_window: u64,
    pub global_bytes_per_token: u64,
    pub local_bytes_per_token: u64,
    pub convolution_slot_bytes: u64,
    pub bundled_draft: Option<InklingDraftFacts>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InklingAllocation {
    pub full_tokens: u32,
    pub local_tokens: u32,
    pub target_global_bytes: u64,
    pub target_local_bytes: u64,
    pub draft_global_bytes: u64,
    pub draft_local_bytes: u64,
    pub convolution_bytes: u64,
    pub speculative_convolution_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InklingPool {
    pub layout: InklingLoopFacts,
    /// None means engine-sized, never a claim of zero allocation.
    pub allocation: Option<InklingAllocation>,
}

pub(super) fn is_looped(config: &Value) -> bool {
    config.get("model_type").and_then(Value::as_str) == Some("inkling2_loop")
        || text_config(config)
            .get("loop_config")
            .is_some_and(|value| !value.is_null())
}

fn required(config: &Value, key: &str) -> Result<u64, String> {
    positive(config, key).ok_or_else(|| format!("Inkling layout needs a positive `{key}`"))
}

fn product(values: &[u64]) -> Result<u64, String> {
    values.iter().try_fold(1u64, |total, value| {
        total
            .checked_mul(*value)
            .ok_or_else(|| "Inkling layout bytes overflow".into())
    })
}

fn local_layers(config: &Value, layers: u64) -> Result<&[Value], String> {
    let local = config
        .get("local_layer_ids")
        .and_then(Value::as_array)
        .ok_or("Inkling layout needs local_layer_ids")?;
    for (index, value) in local.iter().enumerate() {
        if value.as_u64().is_none_or(|id| id >= layers) || local[..index].contains(value) {
            return Err("Inkling local_layer_ids must be distinct physical layer indices".into());
        }
    }
    Ok(local)
}

impl InklingLoopFacts {
    pub fn from_config(config: &Value) -> Result<Self, String> {
        if config.get("model_type").and_then(Value::as_str) != Some("inkling2_loop") {
            return Err(
                "unsupported looped model family; no dense approximation is available".into(),
            );
        }
        let text = text_config(config);
        if text.get("torch_dtype").and_then(Value::as_str) != Some("bfloat16") {
            return Err("Inkling checkpoint does not establish BF16 precision".into());
        }
        let layers = required(text, "num_hidden_layers")?;
        let loop_config = text
            .get("loop_config")
            .ok_or("Inkling loop_config is missing")?;
        if loop_config.get("is_varloop").and_then(Value::as_bool) != Some(false) {
            return Err("variable-loop Inkling caches are not accounted for".into());
        }
        let start = loop_config
            .get("core_start")
            .and_then(Value::as_u64)
            .ok_or("Inkling core_start is missing")?;
        let end = required(loop_config, "core_end")?;
        let passes = required(loop_config, "num_passes")?;
        let block = required(text, "n_layers_per_attn_res_block")?;
        if start >= end || end > layers || passes < 2 || start % block != 0 || end % block != 0 {
            return Err("unsupported Inkling loop bounds or residual-block alignment".into());
        }
        required(loop_config, "gate_rank")?;
        if text
            .get("attn_res_normalize_values")
            .and_then(Value::as_bool)
            != Some(true)
        {
            return Err("Inkling loop K/V messages require normalized residual values".into());
        }
        let visits = product(&[end - start, passes - 1])?
            .checked_add(layers)
            .ok_or("Inkling visit count overflows")?;
        let local = local_layers(text, layers)?;
        let core_local = local
            .iter()
            .filter(|id| id.as_u64().is_some_and(|id| (start..end).contains(&id)))
            .count() as u64;
        let local_visits = product(&[core_local, passes - 1])?
            .checked_add(local.len() as u64)
            .ok_or("Inkling local visit count overflows")?;
        if local_visits == 0 || local_visits == visits {
            return Err("Inkling accounting requires both global and local visit caches".into());
        }
        let heads = required(text, "num_key_value_heads")?;
        let dim = required(text, "head_dim")?;
        let local_heads = required(text, "swa_num_key_value_heads")?;
        let local_dim = required(text, "swa_head_dim")?;
        let hidden = required(text, "hidden_size")?;
        let kernel = required(text, "sconv_kernel_size")?;
        if kernel < 2 {
            return Err("Inkling convolution needs at least two kernel positions".into());
        }
        // configs/inkling.py:225–255: six BF16 conv tensors at EVERY visit,
        // including both global/local K,V tensors even on the other visit type.
        let full_conv = product(&[2, heads, dim])?;
        let local_conv = product(&[2, local_heads, local_dim])?;
        let streams = product(&[2, hidden])?;
        let channels = full_conv
            .checked_add(local_conv)
            .and_then(|n| n.checked_add(streams))
            .ok_or("Inkling convolution channels overflow")?;
        let bundled_draft = config
            .get("mtp_config")
            .filter(|draft| !draft.is_null())
            .map(|draft| -> Result<InklingDraftFacts, String> {
                let draft_layers = required(draft, "num_hidden_layers")?;
                let local = local_layers(draft, draft_layers)?.len() as u64;
                if required(draft, "num_key_value_heads")? != heads
                    || required(draft, "head_dim")? != dim
                    || heads != local_heads
                    || dim != local_dim
                    || required(draft, "hidden_size")? != hidden
                    || required(draft, "sliding_window_size")?
                        != required(text, "sliding_window_size")?
                    || draft.get("markov_head_type").and_then(Value::as_str) != Some("rnn_hidden")
                    || draft.get("torch_dtype").and_then(Value::as_str) != Some("bfloat16")
                {
                    return Err("unsupported bundled Inkling draft geometry or precision".into());
                }
                required(draft, "markov_rank")?;
                let features = draft
                    .get("target_layer_ids")
                    .and_then(Value::as_array)
                    .ok_or("Inkling draft target_layer_ids are missing")?;
                if features.len() < 2
                    || features.last().and_then(Value::as_u64) != Some(visits)
                    || features
                        .windows(2)
                        .any(|pair| match (pair[0].as_u64(), pair[1].as_u64()) {
                            (Some(a), Some(b)) => a >= b,
                            _ => true,
                        })
                {
                    return Err("unsupported Inkling draft target visit selection".into());
                }
                let block_size = required(draft, "block_size")?;
                if block_size < 2 {
                    return Err("Inkling draft block_size must be at least two".into());
                }
                Ok(InklingDraftFacts {
                    layers: draft_layers,
                    global_layers: draft_layers - local,
                    local_layers: local,
                    block_size,
                })
            })
            .transpose()?;
        Ok(Self {
            physical_layers: layers,
            visits,
            global_visits: visits - local_visits,
            local_visits,
            // configs/inkling2.py:75–77 aliases this only for this family.
            context_limit: match text.get("max_position_embeddings") {
                None | Some(Value::Null) => required(text, "model_max_length")?,
                Some(_) => required(text, "max_position_embeddings")?,
            },
            sliding_window: required(text, "sliding_window_size")?,
            global_bytes_per_token: product(&[2, heads, dim, 2, visits - local_visits])?,
            local_bytes_per_token: product(&[2, local_heads, local_dim, 2, local_visits])?,
            convolution_slot_bytes: product(&[visits, kernel - 1, channels, 2])?,
            bundled_draft,
        })
    }

    /// Physical tensors, including each MHA pool's padding PAGE and the
    /// convolution pool's padding SLOT (memory_pool.py:742–748, 983–1007,
    /// 2686–2758). Inkling explicitly DISABLES deduplicated conv windows.
    pub fn allocation(
        &self,
        full: u32,
        local: u32,
        page: u32,
        slots: u64,
        running: u32,
        draft_tokens: u64,
    ) -> Result<InklingAllocation, String> {
        let full_rows = u64::from(full)
            .checked_add(u64::from(page))
            .ok_or("Inkling full rows overflow")?;
        let local_rows = u64::from(local)
            .checked_add(u64::from(page))
            .ok_or("Inkling local rows overflow")?;
        let (draft_full, draft_local) = if draft_tokens > 0 {
            let draft = self
                .bundled_draft
                .as_ref()
                .ok_or("Inkling bundled draft is missing")?;
            let row = self.global_bytes_per_token / self.global_visits;
            (
                product(&[full_rows, row, draft.global_layers])?,
                product(&[local_rows, row, draft.local_layers])?,
            )
        } else {
            (0, 0)
        };
        Ok(InklingAllocation {
            full_tokens: full,
            local_tokens: local,
            target_global_bytes: product(&[full_rows, self.global_bytes_per_token])?,
            target_local_bytes: product(&[local_rows, self.local_bytes_per_token])?,
            draft_global_bytes: draft_full,
            draft_local_bytes: draft_local,
            convolution_bytes: product(&[
                slots.checked_add(1).ok_or("Inkling slots overflow")?,
                self.convolution_slot_bytes,
            ])?,
            speculative_convolution_bytes: product(&[
                u64::from(running) + 1,
                draft_tokens,
                self.convolution_slot_bytes,
            ])?,
        })
    }
}

/// A separate layout arm, not a dense/hybrid approximation. Unmodelled
/// overrides refuse: SPEC §7.2 forbids silently losing state accounting.
fn launch_layout(
    settings: &SglangLaunchSettings,
    args: &[String],
    config: &Value,
    draft: Option<Result<&Value, &str>>,
) -> Result<(InklingLoopFacts, u32, u64), String> {
    let layout = InklingLoopFacts::from_config(config)?;
    for option in [
        "--json-model-override-args",
        "--inkling2-loop-num-passes",
        "--inkling2-loop-share-cache",
        "--enable-unified-memory",
        "--mamba-full-memory-ratio",
        "--disable-radix-cache",
        "--enable-int8-mamba-checkpoint",
        "--enable-linear-replayssm",
        "--enable-linear-replayssm-spec",
        "--enable-scattered-sconv",
    ] {
        if option_value(args, option).0 {
            return Err(format!("Inkling layout cannot account for `{option}`"));
        }
    }
    if settings
        .memory
        .member
        .is_some_and(|member| member.tensor_parallel != 1 || member.pipeline_parallel != 1)
    {
        return Err("Inkling accounting currently supports one rank only".into());
    }
    // Precision is pinned to the measured BF16 path; weight FP8/NVFP4 says
    // NOTHING about KV or convolution storage (SPEC §17).
    for value in [
        settings.common.dtype.as_deref(),
        settings.common.kv_cache_dtype.as_deref(),
        option_value(args, "--speculative-draft-kv-cache-dtype")
            .1
            .as_deref(),
    ] {
        if value.is_some_and(|name| !matches!(name, "auto" | "bfloat16" | "bf16")) {
            return Err(
                "Inkling accounting currently requires BF16 model, KV and bundled draft precision"
                    .into(),
            );
        }
    }
    let page = option_value(args, "--page-size")
        .1
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|page| *page == 128)
        .ok_or("Inkling accounting requires the measured --page-size 128 layout")?;
    if option_value(args, "--swa-full-tokens-ratio")
        .1
        .is_some_and(|value| value.parse::<f64>().ok() != Some(0.1))
    {
        return Err("Inkling accounting currently requires swa_full_tokens_ratio 0.1".into());
    }
    let algorithm = option_value(args, "--speculative-algorithm").1;
    let draft_tokens = match algorithm.as_deref() {
        None => 0,
        Some(name) if name.eq_ignore_ascii_case("DSPARK") => {
            if draft.is_some() || option_value(args, "--speculative-draft-model-path").0 {
                return Err(
                    "Inkling accounting requires the checkpoint's bundled DSpark draft".into(),
                );
            }
            let block = layout
                .bundled_draft
                .as_ref()
                .ok_or("Inkling bundled draft is missing")?
                .block_size;
            if option_value(args, "--speculative-num-draft-tokens")
                .1
                .and_then(|value| value.parse::<u64>().ok())
                != Some(block)
            {
                return Err(format!(
                    "Inkling DSpark accounting requires --speculative-num-draft-tokens {block}"
                ));
            }
            block
        }
        Some(_) => {
            return Err(
                "Inkling accounting supports only the bundled DSpark draft or no speculation"
                    .into(),
            )
        }
    };
    Ok((layout, page, draft_tokens))
}

pub(super) fn sized_pool(
    settings: &SglangLaunchSettings,
    args: &[String],
    config: &Value,
    draft: Option<Result<&Value, &str>>,
) -> Result<SglangPool, String> {
    let (layout, page, draft_tokens) = launch_layout(settings, args, config, draft)?;
    // pool_configurator.py:956–973,1078–1087 charges ALL draft layers at
    // full capacity (a conservative bound), although its physical SWA draft
    // allocation follows the target's SWA ids. Never divide by 24 layers.
    let draft_charge = if draft_tokens > 0 {
        product(&[
            layout.global_bytes_per_token / layout.global_visits,
            layout.bundled_draft.as_ref().unwrap().layers,
        ])?
    } else {
        0
    };
    let per_token = layout
        .global_bytes_per_token
        .checked_add(layout.local_bytes_per_token.div_ceil(10))
        .and_then(|n| n.checked_add(draft_charge))
        .ok_or("Inkling KV charge overflows")?;
    let padding = product(&[
        u64::from(page),
        layout
            .global_bytes_per_token
            .checked_add(layout.local_bytes_per_token)
            .and_then(|n| n.checked_add(draft_charge))
            .ok_or("Inkling KV padding overflows")?,
    ])?;
    let kv = u64::try_from(settings.memory.kv_cache_bytes)
        .map_err(|_| "Inkling KV grant is not positive")?;
    let capacity = kv.saturating_sub(padding) / per_token / u64::from(page) * u64::from(page);
    let full = settings.max_total_tokens.map(u64::from).unwrap_or(capacity);
    if full > capacity || full > u64::from(i32::MAX as u32) || !full.is_multiple_of(u64::from(page))
    {
        return Err("Inkling max_total_tokens exceeds its KV grant or is not page aligned".into());
    }
    let local = full / 10 / u64::from(page) * u64::from(page);
    // pool_configurator.py:280–297: strict inequality, not just window fit.
    if local <= layout.sliding_window.saturating_add(u64::from(page)) {
        return Err(
            "Inkling local KV pool cannot admit one sliding-window request; raise memory.kv_cache"
                .into(),
        );
    }
    let running = settings
        .common
        .max_concurrent_requests
        .unwrap_or(SGLANG_HYBRID_DEFAULT_RUNNING);
    let slots = option_value(args, "--max-mamba-cache-size")
        .1
        .map(|value| value.parse::<u64>())
        .transpose()
        .map_err(|_| "Inkling max-mamba-cache-size is not an integer")?
        .unwrap_or(u64::from(running) * STATE_SLOTS_PER_REQUEST);
    if slots / STATE_SLOTS_PER_REQUEST < u64::from(running) {
        return Err("Inkling convolution slots cannot hold max_concurrent_requests".into());
    }
    let allocation = layout.allocation(
        full as u32,
        local as u32,
        page,
        slots,
        running,
        draft_tokens,
    )?;
    let state = allocation
        .convolution_bytes
        .checked_add(allocation.speculative_convolution_bytes)
        .ok_or("Inkling state bytes overflow")?;
    let memory = &settings.memory;
    let weights = memory
        .weights_bytes
        .and_then(|weights| u64::try_from(weights).ok())
        .ok_or(
            "Inkling sizing needs measured checkpoint weight bytes, including mtp.safetensors",
        )?;
    let held = weights
        .checked_add(kv)
        .ok_or("Inkling static allocation overflows")?;
    let static_bytes = u64::try_from(static_pool_bytes(memory).1).unwrap_or(0);
    let reserved = memory
        .state_bytes
        .and_then(|bytes| u64::try_from(bytes).ok())
        .unwrap_or(0);
    let room = static_bytes.saturating_sub(held).max(reserved);
    let borrow = if derived_request(settings, weights) && memory.device_total_bytes.is_none() {
        u64::try_from(memory.margin_bytes / 2).unwrap_or(0)
    } else {
        0
    };
    if state > room.saturating_add(borrow) {
        return Err(format!("Inkling convolution state needs {state} bytes beside weights and KV; raise engine_config.memory.request or lower max_concurrent_requests"));
    }
    Ok(SglangPool {
        max_total_tokens: settings.max_total_tokens.is_none().then_some(full as u32),
        max_running_requests: Some(running),
        max_mamba_cache_size: if option_value(args, "--max-mamba-cache-size").0 { None } else { Some(u32::try_from(slots).map_err(|_| "Inkling state slot count exceeds engine range")?) },
        static_bytes: grown_static(memory, state),
        kv_bytes_per_token: Some(per_token),
        recurrent_slots: Some(slots), recurrent_bytes: Some(allocation.convolution_bytes),
        speculative_scratch_bytes: Some(allocation.speculative_convolution_bytes),
        reason: Some("Inkling looped visit caches, sliding-window pool, BF16 convolution state and bundled draft accounted separately".into()),
        looped: Some(InklingPool { layout, allocation: Some(allocation) }),
        ..SglangPool::default()
    })
}

/// SPEC §§7.5, 17 / A25–A26: a physical-domain share does not establish
/// a KV grant. Keep known geometry without inventing native allocations.
pub(super) fn engine_sized_pool(
    settings: &SglangLaunchSettings,
    args: &[String],
    config: &Value,
    draft: Option<Result<&Value, &str>>,
) -> Result<SglangPool, String> {
    let (layout, _, _) = launch_layout(settings, args, config, draft)?;
    Ok(SglangPool {
        reason: Some(
            "fixed memory share: Inkling native KV/state capacity is unknown until startup".into(),
        ),
        looped: Some(InklingPool {
            layout,
            allocation: None,
        }),
        ..SglangPool::default()
    })
}
