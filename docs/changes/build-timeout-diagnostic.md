# Status: Kernel-build timeout diagnostic — 2026-12-02 (branch `fix/build-timeout-diagnostic`)

ADR 0014 A27 and SPEC T55 define a diagnostic-only change for watched
vLLM/SGLang and Python TensorFold startup bounds and restart-only wakes.
An Initialize failure records `kernel_build_timeout` as its operation code;
a wake preserves its existing `wake_uncertain` state. Its build-specific
status/UI hint is exposed only while the wake is the latest operation; the
owed Stop can replace it. The journal and owning-host log retain the observation.
Known start/wake wrappers classify; arbitrary engine/log/argument substrings do
not. Enrolled-server outcomes remain generic
until a separate wire change. Default Initialize/wake windows, configuration
resolution and stored snapshot compatibility are unchanged; the default-change
proposal in PR #335 is outside this change.

An observed build timeout no longer makes LMCache `auto` retry without its
connector; ordinary startup failures retain their once-only fallback.
The failed Initialize is terminal, never implicitly relaunched. After verified
owned cleanup, a new Start or future inference activation under normal policy
can retry. Accounting remains charged until gone evidence; #300 Stop behavior
still depends on verified ownership and a peer supporting
`stop_during_initialize`, not an unconditional immediate-stop promise.

After a binary rollback, an older retry whitelist may refuse an affected
deployment's direct Start. Explicitly Stop, then Start that deployment.

I ran focused tests in the touched Rust crates, fmt and clippy with warnings
denied. The locked CI-shaped run passed its first eight steps, including unit
and 434 runtime tests, then found a nullable-field error in the new web fixture.
After correcting that fixture, the locked web-only step passed lint, type
checks, all 260 web tests and the production build. I did not rerun the full
gate or run the deep suite. CPU and Fake-engine tests are not qualification.
Native-engine live qualification of compiler observation, cleanup and cache
continuation remains separate.

# Release note: Fixes

- **Kernel-build deadlines explain what was observed.** Local vLLM, SGLang
  and Python TensorFold Initialize failures can report `kernel_build_timeout`
  with a status/UI recovery hint. A restart-only wake keeps `wake_uncertain`;
  its build-specific hint lasts only until the owed Stop becomes latest.
  The wake journal and owning-host log retain the compiler observation.
  Enrolled-server results remain generic until a separate wire change.
  This is not readiness or proof of progress: the last
  500 ms poll misses builds ending before expiry, in-process Triton/NVRTC and
  compilers outside the group; generic tool names and stuck compilers inside
  the group count, but unrelated external compilers cannot match. No timeout
  default, snapshot or early-release behavior changes. LMCache `auto` no
  longer automatically retries an observed build timeout without its
  connector; ordinary startup failures retain their once-only fallback.
  After cleanup is proven, retry with a new Start; normal inference policy
  may also trigger a fresh activation, but the failed operation never relaunches.
- **Plan cold builds around the compile-job count.** A 2026-12-02 GB10
  SGLang 0.5.21 sample of 19/97 units extrapolates to 5000–7000 job-seconds:
  83–117 minutes at one job, 42–58 at two, 17–23 at five, and 8–12 at ten,
  before loading, graphs and warmup. A separate confirmed two-job GB10 run
  recorded 1956.880 s of kernel spans (MoE 1460.242 s, GEMM 439.748 s),
  graph compilation separately 44.21 s and initialization 2072.23 s; compiler
  RSS reached 22,312,902,656 B with minimum available memory 48,822,788,096 B.
  That different kernel set completed below the two-job extrapolation above.
  One job needs several starts at the default window. CapyCTL does not remove
  the engine's kernel cache. Each new start continues finished units only
  when the engine cache is writable and persistent; an unfinished unit restarts.
  Ephemeral or read-only caches do not guarantee reuse. Explicit Initialize
  and wake controls remain available within the host request deadline
  (default 1800 s, maximum 3600 s); raising that host setting also increases
  the inference-request waiting bound. See
  [first-start configuration guidance](../operations/configuration.md#first-start-kernel-builds).
