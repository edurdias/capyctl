# Excerpts fetched 2026-12-09 from https://raw.githubusercontent.com/sgl-project/sglang/v1.0.0/python/sglang/srt/mem_cache/storage/lmcache/lmcache_unified_radix_cache.py (commit 168f85b3a1d85935da845cef2dd7fdd777329db1)
# Apache-2.0; verbatim imports and methods in a synthetic class wrapper.
# T45 source-shape checks only, not qualification.
from __future__ import annotations

import atexit
import dataclasses
import logging
from array import array
from typing import TYPE_CHECKING, Any, Optional

import torch
from lmcache.integration.sglang.lmcache_mp_metadata import (
    LMCacheExternalFlow,
    LMCachePendingStore,
)
from lmcache.integration.sglang.unified_lmcache_mp_connector import (
    UnifiedLMCacheMPConnector,
)


class LMCacheUnifiedRadixCache:
    def _submit_store(self, req: Req, token_ids: list[int]) -> None:
        key = RadixKey(
            token_ids,
            req.extra_key,
            is_bigram=self.tree_core.is_eagle,
            cache_salt=req.cache_salt,
        ).page_aligned(self.page_size)
        operation = self.lmcache_connector.submit_store(
            req.rid,
            key.raw_token_ids()[: len(key)],
            self.lmcache_connector.device_indices_by_group(
                store_indices,
                mamba_value=mamba_value,
            ),
            device_indices_start=store_start,
            cache_salt=self.lmcache_connector.build_cache_salt(
                req.cache_salt, req.extra_key
            ),
        )

    def reset(self) -> None:
        connector = self.lmcache_connector
        if connector is not None:
            for flow in list(self._external_flows.values()):
                if flow.load is not None:
                    try:
                        flow.load.future.result(timeout=connector.operation_timeout)
                    except Exception:
                        pass
                    connector.complete_load(flow.load, synchronize=False)
                    flow.load_completed = True
                    if flow.prefix_published:
                        # Free only private slots; the tree owns the published suffix.
                        self._release_unused_loaded_slots(flow)
                    else:
                        self.token_to_kv_pool_allocator.free(
                            flow.load.device_indices[flow.released_skip_tokens :]
                        )
                    if flow.mamba_value is not None:
                        self.token_to_kv_pool_allocator.state_slots.free(
                            flow.mamba_value
                        )
                        flow.mamba_value = None
                    self._release_flow_anchor(flow)
            for pending in list(self._pending_stores):
                try:
                    pending.operation.future.result(timeout=connector.operation_timeout)
                except Exception:
                    pass
                connector.complete_store(pending.operation, synchronize=False)
                self.dec_lock_ref(pending.node_id, pending.lock_params)
            self._external_flows.clear()
            self._pending_stores.clear()
            self._pending_store_counts.clear()
            self._session_finish_requested.clear()
            self.prefetch_loaded_tokens_by_reqid.clear()
            connector.end_all_sessions()
        super().reset()
