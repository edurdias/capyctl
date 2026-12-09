# Status: v020 live harness support for vLLM 0.35.0 and LMCache 0.6.0rc1 — 2026-12-08 (branch `live/v020-vllm035-lmcache060rc1`)

Updated `scripts/live/v020/` to support live qualification of vLLM `0.35.0`
(ADR 0018 amendment A6) and preserving-sleep vLLM `0.34.0`/`0.35.0` + LMCache
`0.6.0rc1` (ADR 0034 amendment A5), and recorded the 2026-12-08 owner approval
of the two local discrete-GPU laptop virtual environments (`~/vllm-0.35.0-venv`
and `~/vllm-0.35.0-lmcache060rc1-venv`) in `AGENTS.md`:

- **Checksum-pinned vLLM 0.35.0 & LMCache 0.6.0rc1 policy:** added PyPI
  `x86_64` and `aarch64` wheel SHA-256 pins for `vllm==0.35.0` (`4cc0dd4c`) in
  `scripts/live/v020/release_pins.py` and extended `validate_lmcache_packages`
  to admit `lmcache==0.6.0rc1` with `vllm` `0.34.0`/`0.35.0` or `sglang`
  `0.5.23`, while keeping the existing `0.5.8` refusal for `vllm 0.34.0`
  unchanged.
- **P3 and LC13–LC16 harness rows:** added `P3-vllm035` in
  `scripts/live/v020/rows/engines.py` (with `lmcache: off`), added `VLLM_035`
  aliases in `setup_selection.py` and `v020.py`, and unblocked the preserving
  vLLM arm in `scripts/live/v020/rows/lmcache.py` whenever `LMCACHE_VLLM_035`
  or `LMCACHE_VLLM_034` is supplied (retaining the explicit blocked arm when no
  preserving vLLM environment is mapped).
- **Discrete-GPU session `host_kv_limit`:** added optional `HOST_KV_LIMIT`
  engine-file support in `scripts/live/v020/v020.py` (recorded in evidence) so
  61 GiB discrete-GPU machines can run LC13–LC16's 8 GiB / 12 GiB private pools
  per ADR 0034.
- **Unit tests:** updated and ran `python3 -m unittest discover -s scripts/live/v020 -p 'test_*.py' -v`
  covering the new 0.35.0 pins, 0.6.0rc1 package validation, `P3-vllm035`,
  preserving `LMCACHE_VLLM_035` execution, and `HOST_KV_LIMIT` propagation.

CPU, Fake-engine, install, import, and `engine add` checks are not
qualification. Live qualification of vLLM `0.35.0` and LMCache `0.6.0rc1`
remains owed once the target GPU host is idle.

# Release note: none
