# Excerpt fetched 2026-12-09 from https://raw.githubusercontent.com/sgl-project/sglang/v1.0.0/python/sglang/srt/mem_cache/registry.py (commit 168f85b3a1d85935da845cef2dd7fdd777329db1)
# Apache-2.0; T45 source-shape checks only, not qualification.
def default_radix_cache_factory(ctx: TreeCacheBuildContext) -> BasePrefixCache:
    """Built-in Radix Cache selection chain."""
    params = ctx.params

    is_pure_swa = ctx.is_hybrid_swa and ctx.full_tokens_per_layer == 0
    if ctx.disable_radix_cache:
        if (
            is_pure_swa
            and get_disagg().disaggregation_decode_retraction_backup != "host_pool"
        ):
            from sglang.srt.mem_cache.pure_swa_radix_cache import PureSWARadixCache

            return PureSWARadixCache(params=params)
        return create_unified_radix_cache(ctx)

    if get_memory().enable_lmcache:
        from sglang.srt.mem_cache.kv.plan import TREE_TOKEN
        from sglang.srt.mem_cache.static_kv_storage import kv_storage_of
        from sglang.srt.mem_cache.storage.lmcache.lmcache_unified_radix_cache import (
            LMCacheUnifiedRadixCache,
        )

        allocator = params.token_to_kv_pool_allocator
        storage = kv_storage_of(
            params.req_to_token_pool,
            allocator,
            shape=_static_tree_shape(ctx, allocator),
        )
        # A pure-window model keeps no full-attention prefix in LMCache.
        params.tree_slots = tuple(
            slot
            for slot in storage.tree_slots()
            if not (is_pure_swa and slot.family == TREE_TOKEN)
        )
        return LMCacheUnifiedRadixCache(
            params,
            model_config=ctx.model_config,
            tp_size=ctx.tp_size,
            tp_rank=ctx.tp_rank,
            lmcache_config_file=get_memory().lmcache_config_file,
            forward_stream=ctx.tp_worker.model_runner.forward_stream,
        )

    return create_unified_radix_cache(ctx)
