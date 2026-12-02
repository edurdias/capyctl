# Status: Kernel-build timeout diagnostic — 2026-12-02 (branch `fix/build-timeout-diagnostic`)

ADR 0014 A27 and SPEC T55 define a diagnostic-only change for watched
vLLM/SGLang and Python TensorFold startup bounds and restart-only wakes.
An Initialize failure records `kernel_build_timeout` as its operation code;
a wake preserves its existing `wake_uncertain` state. Its build-specific
status/UI hint is exposed only while the wake is the latest operation; the
owed Stop normally replaces it at once. The journal and owning-host log retain the observation.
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

Direct Start keeps the existing `launch_failed` acceptance semantics: any
qualifying failed Initialize of that instance can match, across generations
and revisions, not only the latest one. All existing cleanup and state guards
still apply; this change does not tighten that query.

After the named review fixes, I ran the focused adapter/controller regressions,
fmt and clippy with warnings denied. The complete locked CI-shaped gate passed
all nine steps, including unit tests, 434 runtime tests, web lint/type checks,
all 260 web tests and the production build. I did not run the deep suite or
merge. CPU and Fake-engine tests are not qualification. Native-engine live
qualification of compiler observation, cleanup and cache continuation remains
separate.

# Release note: Fixes

- **Kernel-build deadlines explain what was observed.** Local vLLM, SGLang
  and Python TensorFold Initialize failures can report `kernel_build_timeout`
  with a status/UI recovery hint. A restart-only wake keeps `wake_uncertain`;
  its build-specific hint is normally replaced at once by the owed Stop.
  The wake journal and owning-host log retain the compiler observation.
  On an enrolled host, the typed reason cannot travel while the engine is alive,
  so the server shows a generic launch failure even though LMCache `auto`'s
  fallback is suppressed; the host's role log (`journalctl -u capyctl-host -o cat`
  for the system service) says the start was building kernels.
  This is not readiness or proof of progress: the last
  500 ms poll misses builds ending before expiry, in-process Triton/NVRTC and
  compilers outside the group; generic tool names and stuck compilers inside
  the group count, but unrelated external compilers cannot match. No timeout
  default, snapshot or early-release behavior changes. LMCache `auto` no
  longer automatically retries an observed build timeout without its
  connector; ordinary startup failures retain their once-only fallback.
  After cleanup is proven, retry with a new Start; normal inference policy
  may also trigger a fresh activation, but each such retry on a shared host may
  release neighbours again to make room; the failed operation never relaunches.
  The model detail's Why panel now opens for any latest operation with a hint,
  including an operation that is still running.
- **Retry after a binary rollback.** An older retry whitelist may refuse an
  affected deployment's direct Start. Explicitly Stop, then Start that deployment.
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
