//! One host-local SGLang assessment, consumed unchanged by fitting and rendering.

use keystone_domain::launch::SglangLaunchSettings;
use serde::Serialize;
use serde_json::Value;

use super::{fit_context, ContextFit, ContextSource, FitInputs, SglangPool, DEFAULT_BLOCK_TOKENS};
use crate::engine_policy::option_names;

/// SPEC §§7.5, 17: calculated allocations, not observed engine use. Unknown
/// layouts retain `None`; a known dense model has zero recurrent state/scratch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SglangBreakdown {
    pub context: ContextFit,
    pub kv_tokens: Option<u32>,
    pub kv_bytes_per_token: Option<u64>,
    /// Usable recurrent slots; the padding slot is included in recurrent bytes.
    pub recurrent_slots: Option<u64>,
    pub recurrent_bytes: Option<u64>,
    /// All intermediate states, or ReplaySSM rings and convolution windows.
    pub speculative_scratch_bytes: Option<u64>,
    pub static_bytes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub looped: Option<super::InklingPool>,
}

/// Immutable launch-time sizing. No checkpoint reads or pool calculations occur
/// when its context, breakdown or render settings are consumed. This does not
/// persist a launch, authorize admission, or attest to engine allocations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SglangSizing {
    context: ContextFit,
    resolved: Result<(SglangLaunchSettings, SglangBreakdown), String>,
}

impl SglangSizing {
    pub fn context(&self) -> &ContextFit {
        &self.context
    }

    pub fn settings(&self) -> Result<&SglangLaunchSettings, &str> {
        self.resolved
            .as_ref()
            .map(|(settings, _)| settings)
            .map_err(String::as_str)
    }

    pub fn breakdown(&self) -> Result<&SglangBreakdown, &str> {
        self.resolved
            .as_ref()
            .map(|(_, breakdown)| breakdown)
            .map_err(String::as_str)
    }
}

/// SPEC §8.2 / T52: fixed-share allocation is engine-sized, not fitted from
/// the upper-bound reservation. A declared context is a requirement, not a
/// claim about the capacity the engine will discover at startup.
pub(super) fn fixed_share(settings: &SglangLaunchSettings) -> SglangSizing {
    let context = ContextFit {
        tokens: settings.common.context_length,
        source: ContextSource::Declared,
        reason: Some(
            "fixed memory share: native KV/state capacity is unknown until startup".into(),
        ),
        warning: None,
        running_limit: None,
        streams: None,
    };
    let breakdown = SglangBreakdown {
        context: context.clone(),
        kv_tokens: settings.max_total_tokens,
        kv_bytes_per_token: None,
        recurrent_slots: None,
        recurrent_bytes: None,
        speculative_scratch_bytes: None,
        static_bytes: settings
            .memory
            .share
            .expect("fixed-share sizing")
            .pool_bytes()
            .expect("validated memory share ceiling"),
        looped: None,
    };
    SglangSizing {
        context,
        resolved: Ok((settings.clone(), breakdown)),
    }
}

/// ADR 0014 A25–A26: retain validated loop facts without claiming capacity.
pub(super) fn fixed_share_pool(
    settings: &SglangLaunchSettings,
    pool: Result<SglangPool, String>,
) -> SglangSizing {
    let mut sizing = fixed_share(settings);
    match pool {
        Ok(pool) => {
            if pool.looped.is_some() {
                sizing.context.reason = pool.reason;
                let (_, breakdown) = sizing.resolved.as_mut().expect("fixed-share assessment");
                breakdown.context = sizing.context.clone();
                breakdown.kv_tokens = None;
                breakdown.looped = pool.looped;
            }
        }
        Err(reason) => sizing.resolved = Err(reason),
    }
    sizing
}

pub(super) fn resolve(
    settings: &SglangLaunchSettings,
    profile_args: &[String],
    config: Result<&Value, String>,
    draft: Option<Result<&Value, &str>>,
    pool: Result<SglangPool, String>,
) -> SglangSizing {
    // SPEC §8.2 / ADR 0014 §2: declared values precede fitted ones, and a
    // host-fixed context is neither duplicated nor warned about by the fit.
    let host_fixed = settings.common.context_length.is_none()
        && option_names(profile_args).is_ok_and(|names| names.contains("--context-length"));
    let mut context = if host_fixed {
        ContextFit {
            tokens: None,
            source: ContextSource::HostFixed,
            reason: Some("the installation's host-fixed args set `--context-length`".into()),
            warning: None,
            running_limit: None,
            streams: None,
        }
    } else {
        fit_context(
            FitInputs {
                declared: settings.common.context_length,
                kv_cache_bytes: settings.memory.kv_cache_bytes,
                kv_cache_dtype: settings.common.kv_cache_dtype.as_deref(),
                dtype: settings.common.dtype.as_deref(),
                block_tokens: None,
                reserved_blocks: 0,
                draft,
                vllm: None,
                sglang: true,
            },
            config,
        )
    };
    if !host_fixed {
        // SPEC §§7.5, 17 / ADR 0014 A26: the looped layout fits full and
        // window caches together, including the bundled draft and padding.
        // Generic physical-layer fitting must not overwrite that assessment.
        if let Ok(pool) = &pool {
            if let Some(looped) = &pool.looped {
                let capacity = pool.max_total_tokens.or(settings.max_total_tokens);
                context = ContextFit {
                    tokens: settings.common.context_length.or_else(|| {
                        capacity
                            .map(|tokens| u64::from(tokens).min(looped.layout.context_limit) as u32)
                    }),
                    source: if settings.common.context_length.is_some() {
                        ContextSource::Declared
                    } else {
                        ContextSource::Fitted
                    },
                    reason: pool.reason.clone(),
                    warning: settings.common.context_length.and_then(|declared| {
                        if u64::from(declared) > looped.layout.context_limit {
                            Some(
                                "declared context exceeds Inkling's checkpoint context limit"
                                    .into(),
                            )
                        } else if capacity.is_some_and(|capacity| declared > capacity) {
                            Some("declared context exceeds Inkling's full KV pool".into())
                        } else {
                            None
                        }
                    }),
                    running_limit: pool.running_limit,
                    streams: None,
                };
            }
        }
        match &pool {
            Ok(pool) => {
                context.running_limit = pool.running_limit;
                if let (ContextSource::Fitted, Some(tokens), Some(pool_tokens)) =
                    (context.source, context.tokens, pool.max_total_tokens)
                {
                    let held = pool_tokens - pool_tokens % DEFAULT_BLOCK_TOKENS;
                    if held < tokens && held > 0 {
                        context.tokens = Some(held);
                        context.reason = Some(match context.reason.take() {
                            Some(reason) => {
                                format!("{reason}; held to the KV pool the recurrent state leaves")
                            }
                            None => "held to the KV pool the recurrent state leaves".into(),
                        });
                    }
                }
            }
            Err(refusal) => context.warning = Some(refusal.clone()),
        }
    }
    let resolved = pool.map(|pool| {
        let mut rendered = settings.clone();
        rendered.common.context_length = context.tokens;
        rendered.max_total_tokens = rendered.max_total_tokens.or(pool.max_total_tokens);
        if let Some(running) = pool.max_running_requests {
            rendered.common.max_concurrent_requests = Some(running);
        }
        rendered.max_mamba_cache_size = pool.max_mamba_cache_size;
        rendered.static_allowance_bytes = pool.static_allowance;
        if let Some(bytes) = pool.static_bytes {
            rendered.memory.margin_bytes = rendered.memory.request_bytes - bytes;
        }
        let breakdown = SglangBreakdown {
            context: context.clone(),
            kv_tokens: rendered.max_total_tokens,
            kv_bytes_per_token: pool.kv_bytes_per_token,
            recurrent_slots: pool.recurrent_slots,
            recurrent_bytes: pool.recurrent_bytes,
            speculative_scratch_bytes: pool.speculative_scratch_bytes,
            static_bytes: super::static_pool_bytes(&rendered.memory).1,
            looped: pool.looped,
        };
        (rendered, breakdown)
    });
    SglangSizing { context, resolved }
}
