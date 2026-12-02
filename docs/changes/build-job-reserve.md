# Status: The engine build-job limit holds back the free reserve and budgets 11 GiB a job — 2026-12-03 (branch `fix/330-build-job-reserve`)

Issue #330, SPEC §13.3 (amended 2026-12-03), §7.2, ADR 0025 (a memory domain's
`free_reserve`) and ADR 0028 §2.1 (a `MAX_JOBS` in the resolved engine env
wins).

Measured in the 0.2.0 certification campaign (SGLang 0.5.23, a 32 GiB
deployment on a 121 GiB unified-memory GB10, nothing else running): 117.9 GiB
available before the start, `MAX_JOBS=10`, nine `cicc` jobs of 7.12 to 10.61 GB
each (up to 9.9 GiB), 80.7 GB in compilers, and 12.8 GiB available at the
minimum. The old limit,
`clamp(floor((availability − unified Ready charge) / 8 GiB), 1, CPUs)`, divided
the whole remainder among jobs, so the compilers spent the free reserve the
host policy promises, and 8 GiB a job was below what jobs use.

The limit is now
`clamp(floor((availability − Ready charge − free reserve) / 11 GiB), 1, CPUs)`
(`crates/capyctl-adapters/src/engine_env.rs`):

- `BUILD_JOB_BYTES` is 11 GiB (the measured maximum of 9.9 GiB with a margin),
  with the measurement and its engine version in its comment.
- The reserve is the effective host policy's `free_reserve` of the pool the
  compilers draw from (`build_pool_reserve_bytes`): the `unified` domain's on a
  unified-memory machine, the one `distinct` system domain's on a discrete
  machine (the compilers run in host RAM there; no Ready charge, as before).
  It rides from the frozen effective deployment to Initialize beside the Ready
  charge: `NativeLaunch::build_reserve_bytes` for SGLang and
  `build_reserve_bytes` on the vLLM and TensorFold plans. Every launch path
  carries the effective host policy, so none falls back to a default share of
  capacity. When availability or the reserve is unknown the result stays 1,
  and it is never below 1; one job can still take about 10 GiB, so a first
  build needs that much free memory.
- The host log line states the arithmetic: available memory, Ready charge,
  free reserve, what is left, the 11 GiB per job and the CPU count.
- Memory already promised to other starts on the same pool but not yet
  resident is not subtracted. The step execution context carries only the
  launching deployment's own footprint, not the host's ledger, and no new
  plumbing was added for it; it stays a limit, so do not start two cold builds
  on one pool at once.
- An explicit `MAX_JOBS` in the resolved engine env still wins, and
  `FLASHINFER_NVCC_THREADS` is unchanged.

On the measured machine the new rule gives 5 jobs
((117.9 − 32 − 24.2) / 11 = 5.6), an estimated minimum of about 35 GiB
available, at the cost of a slower first build. `docs/operations/install.md`
and `configuration.md` describe the limit and how to set `MAX_JOBS` by hand.

Tests (T21, T26): `engine_env` unit tests for the measured machine (5 jobs and
the log line), a discrete machine, unknown availability or reserve, a reserve
larger than the remainder (1 job), the override, the reserve held back at the
floor, and the new 11 GiB per job; the two cgroup-headroom tests in
`host_memory` were updated for the new arithmetic (they pinned 8 GiB per job
with no reserve), and still show cgroup-bounded availability flowing through.
CPU and Fake-engine tests are not qualification. Live check still needed: a
first start with an empty compilation cache on a GPU machine, recording
`MAX_JOBS`, the compilers' peak resident memory and the minimum available
memory.

# Release note: Fixes

- **First engine builds keep the free memory reserve.** The automatic limit on parallel kernel-compile jobs now holds back the host's free memory reserve and budgets 11 GiB a job (it was 8 GiB, and the jobs were measured at up to 9.9 GiB): on a 121 GiB unified-memory machine with a 32 GiB deployment, the old limit ran 10 jobs that took the machine down to 12.8 GiB available, and the new one runs 5. A first start that compiles kernels is slower; an explicit `MAX_JOBS` still wins, and the host log shows the arithmetic.
