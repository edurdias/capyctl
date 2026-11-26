# Status: Cgroup-aware compile headroom — 2026-11-26 (branch `fix/compile-headroom-cgroup`)

Issue #260: engine compile limits now consume the same host-memory observation as admission (SPEC §§7.2, 13.3), rather than independently parsing `MemAvailable`. The shared reader lives in adapters and remains the agent's memory API. Availability is the minimum of host availability and each cgroup-v2 ancestor's limit minus usage, crediting reclaimable inactive file pages. Existing unreadable-source behavior, unified Ready charges, CPU bounds and explicit compile-job overrides are preserved. Launch notices describe host available memory rather than claiming a raw `MemAvailable` reading.

CPU fixtures cover tight child and ancestor limits, reclaimable cache, unreadable sources, CPU bounds and explicit overrides. Affected adapter and agent library tests pass (462 passed, 2 ignored); affected-crate all-target clippy passes with warnings denied, and formatting completed. CPU and Fake-engine tests are not native-engine qualification; a cold kernel-build check under a memory-limited cgroup remains needed. No live checks were performed.

# Release note: Fixes

- **Container-aware kernel compilation.** Automatic engine compile-job limits now use cgroup-v2-aware available memory, including ancestor limits and reclaimable page cache. Explicit `MAX_JOBS` overrides still win.
