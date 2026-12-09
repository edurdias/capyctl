# Status: Sample discrete GPU before host memory during live admission — 2026-12-09 (branch `fix/observe-gpu-before-host-memory`)

Caught live during 0.3.0 qualification on the discrete-GPU laptop: after the GPU idled into runtime power management (D3cold), the first `nvidia-smi` call took 2,024 ms (subsequent calls took 36 ms). Because `HostMemoryObservation::observe_sampled` read `/proc/meminfo` before calling the GPU sampler, the host memory observation was already older than the 2 s default `observation_ttl` when `nvidia-smi` returned, causing live admission to fail repeatedly with `stale resource observation` across backoff retries.

- **Change:** `HostMemoryObservation::observe_sampled` now reads the GPU sampler before host memory and still collects process residency after both availability readings (preserving ADR 0007's availability-before-residency invariant and matching `observe_for_policy` from #384).
- **Tests:** Added `observe_sampled_reads_gpu_before_host_memory_and_both_before_residency` in `crates/capyctl-cli/src/host_observation.rs`, failing before the fix and passing after; `scripts/ci-local.sh --deep` passes.
- CPU and Fake-engine tests are not qualification; live re-check on a discrete-GPU laptop waking from idle remains to confirm the fix on hardware.

# Release note: Fixes

- **Discrete-GPU standalone starts no longer fail with stale observations after idle.** When a discrete laptop GPU wakes from runtime power management, standalone live admission now samples the GPU before host memory so a slow GPU wake does not age the host memory reading past the 2 s freshness window.
