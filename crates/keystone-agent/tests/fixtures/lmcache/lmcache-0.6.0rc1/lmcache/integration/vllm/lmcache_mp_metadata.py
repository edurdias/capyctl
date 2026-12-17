# Excerpt of LMCache v0.6.0rc1 lmcache/integration/vllm/lmcache_mp_metadata.py (Apache-2.0), kept for Keystone source-recognition tests.
# Source: https://github.com/LMCache/LMCache/blob/v0.6.0rc1/lmcache/integration/vllm/lmcache_mp_metadata.py
# Tag commit: 521ac9cd6b92926a92ae84e8b5d4ce5b7a63474e. CPU and Fake-engine tests are not qualification.

class LMCacheMPRequestTracker:
    def __init__(self, request: "Request") -> None:
        self._request = request
        self.request_id = request.request_id
        self.cache_salt: str = request.cache_salt or ""
        request_configs = extract_request_configs_from_request(request)
        self.max_offload_tokens = None
        offload_limit_key = "lmcache.max_offload_tokens"
        if request_configs is not None and offload_limit_key in request_configs:
            limit = request_configs[offload_limit_key]
            if type(limit) is int and limit >= 0:
                self.max_offload_tokens = limit
            else:
                logger.warning(
                    "Ignoring %s: expected a non-negative integer", offload_limit_key
                )
                del request_configs[offload_limit_key]
        self.request_configs = apply_lora_tag(request_configs, request.lora_request)
        self.lookup_started_at = None
        self.all_token_ids = request.all_token_ids
        self.num_prompt_tokens = request.num_prompt_tokens
        self.allocated_block_ids = {}
        self.num_engine_computed_tokens = 0
        self.num_stored_tokens = 0
        self.store_scheduled = False
        self.num_vllm_hit_tokens = 0
        self.num_lmcache_hit_tokens = 0
        self.unfull_chunk_boundaries = set()
        # Pooling requests carry no sampling params and never decode.
        sampling_params = getattr(request, "sampling_params", None)
        self.ends_at_prompt = sampling_params is None or sampling_params.max_tokens == 1
        self.apc_covered_tokens = 0
        self.need_full_lookup = False
        self.pending_free_ranges = []
        self.state = LMCacheMPRequestState.PREFETCHING
        self.packed_tokens = bytearray()
        self.mm_adjusted_prompt_ids = []
        mm_hashes, mm_positions = extract_mm_features(request)
        if mm_hashes and mm_positions:
            prompt_token_ids = request.prompt_token_ids
            assert prompt_token_ids is not None
            prompt_ids = _make_token_ids_tensor(prompt_token_ids)
            apply_mm_hashes_to_token_ids(prompt_ids, mm_hashes, mm_positions)
            self.mm_adjusted_prompt_ids = prompt_ids.tolist()
