# Excerpt fetched 2026-12-09 from https://raw.githubusercontent.com/sgl-project/sglang/v1.0.0/python/sglang/srt/arg_groups/fields/memory.py (commit 168f85b3a1d85935da845cef2dd7fdd777329db1)
# Apache-2.0; T45 source-shape checks only, not qualification.
class MemoryFields:
    enable_lmcache: A[
        bool, "Using LMCache as an alternative hierarchical cache solution"
    ] = False
    lmcache_config_file: A[
        Optional[str],
        "Path to the LMCache YAML configuration file",
    ] = None
