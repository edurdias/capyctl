# Engine build-job reserve — 2026-12-02

Issue #330; SPEC §13.3 and §7.2; ADR 0025 (`free_reserve`); ADR 0028 §2.1
(an explicit `MAX_JOBS` in the resolved engine environment wins).

The automatic kernel-build limit is
`clamp(floor((availability − pool Ready charge − free reserve) / 11 GiB), 1, CPUs)`.
It previously divided availability less the unified Ready charge by 8 GiB,
without holding back the reserve.

The 2026-12-02 measurement in the 0.2.0 certification campaign used SGLang
0.5.23, a 32 GiB deployment on a 121 GiB unified-memory GB10, and no other
work: 117.9 GiB available before launch, `MAX_JOBS=10`, nine `cicc` jobs of
7.12–10.61 GB each (up to 9.9 GiB), 80.7 GB in compilers, and a minimum
12.8 GiB available. The 11 GiB per-job budget adds margin to that measured
maximum. On the same figures with a 24.2 GiB reserve, the new count is 5;
about 35 GiB minimum availability is an estimate, not a new measurement.
With 117 GiB available, a 95 GiB Ready charge and an 8 GiB reserve, the count
is 1, not 2.

The Ready charge and reserve come from the pool the compilers use:

- On unified-memory hosts, Ready allocations on unified domains and that
  pool's reserve are subtracted.
- On discrete-GPU hosts, Ready allocations on the single `distinct` system
  domain, including the engine's host-RAM allocations, and that domain's
  reserve are subtracted. Device-memory allocations are not subtracted.
- Standalone uses the current host policy's reserve at launch, not the
  deployment's frozen policy snapshot. An enrolled host uses its approved
  host document.

Unknown availability or reserve gives 1 job, and the count never falls
below 1. One job can still take about 10 GiB, so the floor cannot guarantee
the reserve when memory is scarce. Other starts' promised but not yet
resident memory is not plumbed into this launch layer; do not run concurrent
cold builds on one pool. The launch log reports availability, pool Ready
charge, reserve, remaining build budget, per-job budget and CPU count.

Fewer parallel jobs can make the first compile exceed the Initialize
window; the start fails at that deadline. Set `timeouts.initialize` or
`--initialize-timeout` and a `request_deadline` that permits the longer
window. Already compiled kernels may remain cached for the next start;
reuse is not guaranteed. An explicit `MAX_JOBS` still wins and bypasses
the automatic budget: use it only when the host is known idle and enough
memory remains for Ready allocations, reserve and build jobs.
`FLASHINFER_NVCC_THREADS` is unchanged.

CPU and Fake-engine tests are not qualification. The owed live check is a
first start with empty compilation caches on a GPU machine, recording the
automatic `MAX_JOBS` and reserve/budget log, compilers' peak resident memory,
minimum available memory, and time to Ready against the configured Initialize
window and request deadline. The Flash-Next SGLang release check allows
5400 s, rather than the former 2700 s bound based on a 1745 s two-job run;
the one-job time remains to be measured.

# Release note: Fixes

- **Kernel builds budget for the host's free memory reserve.** The automatic limit holds back the build pool's Ready allocations and current reserve, and budgets 11 GiB per job instead of 8 GiB. Discrete-GPU hosts include the engine's host-RAM allocations. Fewer jobs can make a first compile exceed the Initialize deadline; raise `timeouts.initialize` or use `--initialize-timeout` with a sufficient `request_deadline`. An explicit `MAX_JOBS` still wins; use it only on a known-idle host with enough memory. Launch logs show the arithmetic.
