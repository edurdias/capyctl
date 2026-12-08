# Status: LMCache 0.6.0rc1 source audit and 0.6.x admission — 2026-12-08 (branch `audit/lmcache-0.6.0rc1`)

Audited upstream LMCache `v0.6.0rc1` (`521ac9cd`, owner-approved 2026-12-08)
against CapyCTL's LMCache integration, source-shape checks, telemetry opt-outs,
and SHM/FD-socket cleanup (ADR 0033 §1, ADR 0034 amendment A5, T45), keeping
the change self-contained and schema-free for backport to `release/0.2`.

- **OpenTelemetry conflict lifted upstream:** `v0.6.0rc1` removes the
  `opentelemetry-api <= 1.40.0` cap (`opentelemetry-api >= 1.20.0`,
  `opentelemetry-sdk >= 1.20.0`, `opentelemetry-exporter-otlp >= 1.20.0`), so
  every runtime requirement intersects cleanly with vLLM 0.34.0 and 0.35.0
  without downgrades or resolver overrides. PyPI wheels target `torch==2.14.0`
  on CUDA 13.0 (`cu130`), matching vLLM 0.34.0 directly; on vLLM 0.35.0
  (`cu132`), native ops must be verified live or built from source with
  `--no-build-isolation` against vLLM's installed `torch`.
- **Version gate widened to 0.6.x:** updated `lmcache_version_supported` in
  `crates/capyctl-config/src/lmcache.rs` to admit `0.5.6+` (`0.5.x`) and
  `0.6.x` (including `0.6.0rc1`, parsed as `(0, 6, 0)`), while continuing to
  refuse releases below `0.5.6` and untested minor lines (`0.7.x`, `1.x`).
- **Source-shape and cleanup audit:** verified server options
  (`--http-access-log` and `--http-log-level` added, `--rocm-host-event-wait`
  removed; distributed and observability configs unchanged), `usage_context.py`
  unchanged, `ReconfigureInstanceMiddleware` scoped to `/reconfigure/*`,
  `fd_channel.py` (`lmcache_fd_<port>.sock`) and `cpu/shm.py`
  (`lmcache_kv_<pid>_<n>`) cleanup names unchanged, and every salt/connector
  shape intact.
- **Fixtures, tests and docs:** added verbatim `lmcache-0.6.0rc1` source
  fixtures covering vLLM 0.35.0 and SGLang 0.5.23 across `LmcacheDriven` and
  `EngineDriven` transfer modes plus salt-loss mutations, added ADR 0034
  amendment A5, and updated the engine and error guides.

CPU and Fake-engine tests are not qualification. No certified parking row is
added; live LC13–LC18 qualification remains owed (under `lmcache: auto`,
`restart_only` enables LMCache immediately while parking reports
`park_unqualified`; `lmcache: required` runs uncertified with parking on the
recognized preserving sleep chain).

# Release note: Engines

- **LMCache 0.6.x (including 0.6.0rc1) support for vLLM 0.34.0 and 0.35.0.**
  CapyCTL now accepts LMCache 0.6.x releases (including `0.6.0rc1`, which lifts
  the upstream `opentelemetry-api <= 1.40.0` cap that blocked vLLM 0.34.0 and
  0.35.0) alongside 0.5.6+ on the 0.5.x line, retaining all launch-time
  `cache_salt`, transfer-mode, and sleep-preservation shape checks. Live
  qualification (LC13–LC18) remains pending before adding certified parking rows.
