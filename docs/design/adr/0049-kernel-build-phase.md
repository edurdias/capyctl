# ADR 0049 — Kernel compilation as a phase of Start

**Status:** Proposed (owner approval required; next minor release).
**Amends if accepted:** SPEC §§6, 7.2–7.3, 8.1.1, 10, 13.2–13.3, 14, 15 and 17; ADR 0014 A12/A27 (build observations and startup bounds), ADR 0017 (negotiated launch contract), ADR 0033 §8 (LMCache failure classification).
**Related:** ADR 0011 (terminal attempts and owned cleanup), ADR 0015 (instances), ADR 0023 (Python TensorFold caches), ADR 0028 (groups). Pending branch contracts: ADR 0044 (engine installation), ADR 0046 (desktop status), ADR 0047 (held startup) and ADR 0048 (admission query), linked under Sources.

## Context

The owner decided on 2026-12-03: “treat compiling as its own phase: show progress, give it its own time allowance separate from the request deadline, and give up when the build makes no progress for a while rather than at a fixed total; so a first start succeeds in one go however long it honestly takes.” I propose the contract below for that direction. It changes no 0.2.0 or 0.2.1 behavior and does not accept or implement the closed default-window proposal.

The [0.2.0 remarks](../../operations/release-notes-0.2.0.md#remarks-for-people-trying-this-release) and [first-start guidance](../../operations/configuration.md#first-start-kernel-builds) describe the present problem. The vLLM/SGLang derived Initialize window is `min(120 s + 10 s/GB + 480 s, 1800 s)`, capped by the request deadline (default 1800 s, maximum 3600 s). A deadline after arm ends that attempt; there is no automatic retry. An on-demand caller can already receive retryable HTTP 503 while its accepted start continues. The operation and the inference request are not the same lifetime.

Issue [330](https://github.com/edurdias/capyctl/issues/330) led to the reserve-aware compile-job limit in `crates/capyctl-adapters/src/engine_env.rs`. The automatic count is `clamp(floor((available − pool Ready charge − free reserve) / 11 GiB), 1, usable CPUs)`. Compiler RAM comes from unified memory or, on discrete machines, host RAM, not VRAM. This bounds parallelism, not process memory: one job can still exceed available headroom, explicit `MAX_JOBS` overrides the calculation, and other starts' unresident promises are not subtracted by today's launch helper.

The evidence has different scopes; I do not combine them into a benchmark:

| Evidence | What it establishes |
|---|---|
| SGLang 0.5.21, about 121 GiB unified memory, 19 sampled units from a 97-unit set | The bounded one-job attempts completed seven units in 513 summed command-seconds (longest 190 s), then twelve in 575 (longest 152 s). Neither completed the full set. Extrapolation implies 5000–7000 job-seconds: 83–117 minutes at one job, 42–58 at two, 17–23 at five, 8–12 at ten. These are estimates, not measured full-build durations or scaling guarantees. |
| Issue 330's five-job live check | A first start expired at 740 s after 79 of 97 outputs. An unchanged second start reused completed work and reached Ready in 270 s. Reuse requires a writable, persistent engine cache; unfinished units restart. |
| A different two-job unified-memory build | Kernel command spans totalled 1956.880 s; graph compilation was separately 44.21 s and whole initialization 2072.23 s. These scopes overlap and must not be added. Compiler RSS peaked at 22,312,902,656 B; minimum available memory was 48,822,788,096 B. |

[PR 346](https://github.com/edurdias/capyctl/pull/346) and [ADR 0014 A27](0014-deployment-engine-configuration.md#amendment-a27--kernel-build-timeout-diagnostic-2026-12-02-t55) deliver a narrower diagnostic. `kernel_build_timeout` means the last 500 ms observation saw a compiler in the owned process group at expiry, not that it was making progress. `kernel_builds.rs` retains spans for excluding build-contaminated startup samples. The enrolled server cannot carry this alive-launch detail through its current gone-only `launch_failure` field.

Closed draft [PR 335](https://github.com/edurdias/capyctl/pull/335), branch `fix/build-window`, tried adding 7000 s inside the existing 1800 s cap, which simply made new derived defaults select the cap. Its separate two-hour/progress-aware section was a proposal, not runtime support. It stayed draft for client-clock acceptance slack, longer-held reservations and evicted victims, old-host Stop limitations, frozen-snapshot rollback, provisional finalization and restart-only wake decisions. The owner closed it in favor of this phase design; its branch's “accepted fallback” wording is not the current decision. The shipped diagnostic split, not that branch, governs A27.

The local limits study also recommends an explicit planned solo measurement rather than surprise preparation on a real request. Its accounting finding remains important: excluding compiler samples from reusable engine peaks does not mean compiler RAM is free or safely bounded.

## Decision

### 1. A named sub-state, observed by the owning host

I propose `building_kernels`, displayed as **building kernels**, within an instance's running Start/Initialize (or respawning Wake) operation. It is not Ready, a second deployment, a new automatic attempt, or permission to dispatch inference. Keep desired state and ordinary lifecycle state unchanged; expose `startup.phase` separately as `initializing`, `building_kernels`, `checking_readiness` or `waiting_for_build_slot`.

The host watches from spawn through completion of the protected readiness check. Retain the 500 ms process cadence. Verify the recorded engine's boot ID, PID and start ticks, then group membership and each child's start identity. A compiler outside that group, or a reused PID, cannot qualify. The present tool set in `crates/capyctl-launchers/src/group_observation.rs` is the starting allowlist: `nvcc`, `cicc`, `ptxas`, `cudafe++`, `fatbinary`, `nvlink`, `cc1plus`, `cc1`, `c++`, `g++`, `gcc`, `cc`, `ld`, `collect2`, `as`, `ninja`, `make` and `cmake`. Build drivers such as ninja/cmake count even while waiting for their children; their presence alone is never progress. This is a best-effort classification of trusted owned code, not an authenticity test of a process name.

| Engine family | Entry evidence and cache scope |
|---|---|
| vLLM | An owned compiler/build driver for FlashInfer, PyTorch extensions or other version-audited startup JIT. Observe only the launch's resolved FlashInfer, torch-extension, torch-compile and Triton roots that the adapter can identify. A torch-compile cache hit or Python worker's CPU activity is not itself evidence of compilation. |
| SGLang | The same owned tools, including SGLang/FlashInfer extension and GEMM builds. Resolve roots from the effective engine environment and the audited installed version's layout, not from a presumed global cache path. The observed 97 outputs describe one build graph, not all SGLang starts. |
| TensorFold Python line | The same tools during startup/canary-triggered CUDA extension work. The existing adapter supplies `TORCH_EXTENSIONS_DIR` under `<role state>/engines/tensorfold/<build fingerprint>/torch_extensions`; extension subdirectories hold objects, a linked `<name>.so` and a build lock. A linked, unlocked extension is reusable evidence, not proof that every needed extension exists. |
| llama.cpp and TensorFold native line | No automatic Python-JIT allowance merely because the family has a Python relative. Their compiled installations retain ordinary startup timing unless a separately audited adapter adds observable startup compilation. Custom engines receive no inferred compiler/cache contract from their display name. |

A version-audited JIT cache writer can also supply entry evidence when the host correlates a process in the owned group, an open output file beneath an approved kernel-cache root, and a recognized build-output/manifest change. Generic Python processes, generic file writes, weight downloads, log growth and cache metadata touches do not qualify. CPU time from an ordinary Python worker never becomes “compiler CPU” just because it writes a cache. File-descriptor correlation is best effort; absence is unknown, not evidence of no build.

Enter on the first qualifying observation, charging from the preceding poll to avoid losing that interval. Leave after **30 seconds** without a qualifying compiler/writer observation, or when the adapter begins its actual model-readiness check. A listener answering HTTP is not model readiness (SPEC §6.1). The readiness check remains watched: TensorFold can compile during its canary, so a new observed build re-enters the phase and pauses that check's startup budget too. A single polling gap cannot resume dispatch or reset any allowance. Read failures are `unknown`, not a fabricated clear poll; they do not satisfy the settle interval.

In-process Triton, NVRTC, LLVM or engine code without an attributable output/marker cannot be recognized reliably from `/proc`. It keeps the ordinary Initialize bound and is reported as unobserved, not labelled stalled. This design cannot promise unlimited one-attempt completion for invisible compilation, failing compilers, missing cache permissions, memory exhaustion or a safety-bound expiry. Qualification must disclose these limits; later engine cooperation can improve coverage without inventing observations now. Compilation after Ready is not a new Start phase and is outside this startup-only allowance.

### 2. Honest progress, with nullable totals

The host supplies a bounded observation, not a log parser that guesses a percentage:

- **Completed outputs:** count distinct recognized completed build targets in the active graph/cache namespace. Include reused completed targets separately from `outputs_completed_this_start`. `.o`, cubin and linked extension outputs are different units; an adapter must name its `unit_kind` and avoid counting an object and its linked library as two instances of the same target. Exclude temporary files, source files, lock files and incomplete outputs. State when an output is merely observed rather than verified reusable.
- **Expected outputs:** nullable. A complete, current, version-audited `build.ninja` graph or engine build manifest can enumerate that graph's expected compile outputs without running it. It does not prove that later JIT graphs will not appear. `.ninja_log` records finished commands, not an expected total; its row count is not a denominator. A historic “97” is never a denominator for another version/configuration. Show `79 / 97 outputs (current graph)` only while numerator and denominator refer to the same frozen graph identity. Otherwise show `79 built; total unknown`, never a percentage. Graph changes replace the scoped counters explicitly; cumulative elapsed/allowance clocks do not reset.
- **Compiler CPU:** cumulative user plus system CPU deltas of identified compiler workers, keyed by boot/PID/start ticks. Keep accrued deltas when workers exit and baseline new identities without carrying a reused PID's counters. Count no ancestor's child CPU again. Ninja/cmake waiting, process count, log chatter and mere process survival do not establish forward progress. CPU advancement demonstrates activity, not useful completion; the absolute safety bound catches a spinning compiler.
- **Cache growth:** allocated output bytes and change since the launch baseline, with sample time and completeness. It is supporting evidence, not a completion percentage. Growth can be temporary and outputs can be replaced or removed. Shared-cache changes not attributable to this launch are not its progress.

Today CapyCTL provisions a private versioned extension directory for Python TensorFold (`crates/capyctl-agent/src/engine_cache.rs`). vLLM/SGLang otherwise use the engine's resolved cache environment/defaults beneath the role user's home; the adapters do not currently supply a universal cache tree or expected total. The implementation must add a version-audited, data-only cache locator for each supported family. It must not assume that setting a new root preserves existing cache reuse, import the engine to discover a path, scan the whole home directory, or treat a writable shared tree as owned by this operation. Unknown roots yield null counters. Writable/persistent/reuse status is `verified`, `unverified` or `unavailable`, with its actual evidence, not an unconditional retention promise.

Read recognized roots without following symlinks outside them. Sample cache metadata at most every **5 seconds** on the blocking pool, bounded to **50,000 entries, 8 MiB metadata and 2 seconds per observation**. Use build manifests and recorded file identities, not full-cache rehashes each poll. Overflow/unreadability reports partial or unavailable counters and cannot establish a total or completed-target progress. No cache observer deletes files or clears locks; existing TensorFold stale-lock removal still requires proof that every recorded possible owner is gone.

### 3. Separate build allowance; pause only the non-build clock

I choose **a paused Initialize/Wake clock plus separately bounded cumulative build time**, rather than a larger ordinary window. Preserve the existing resolved Initialize/Wake duration, including explicit overrides, as the non-build budget. It advances outside observed build spans; the 30-second settle interval belongs to the build span. All episodes in one attempt share the same remaining budgets. Do not grant a fresh Initialize window on phase exit.

The host enforces three quantities using monotonic elapsed time:

1. Non-build elapsed must remain within the original Initialize/Wake duration.
2. While building, fail after **10 minutes without either a newly completed attributable output or advancing compiler CPU time**. A new process, mere write timestamp, directory/log growth or driver CPU alone does not reset this timer. Establish the baseline at first entry; only actual progress resets it. A later build episode does not erase a previous episode's progress record, although time outside the build phase is not alleged build inactivity.
3. Cumulative observed build time has an **8-hour absolute safety bound** per attempt, even if CPU keeps advancing. It is a backstop, not the expected build duration or a duration chosen from model size. Phase re-entry, manifest changes, reconnect and role restart never reset it.

Ten minutes is a proposed default, not a qualified universal threshold. It is over three times the **190 s longest sampled single command** in the bounded one-job evidence; that sample is not a maximum over the 97-unit set. More importantly, a genuinely slow unit can keep going beyond ten minutes while its compiler CPU advances, even without a new output. Real hardware must establish the longest observed CPU-silent interval, including link steps, throttling and filesystem waits, before release. Eight hours gives substantial headroom above the one-job 83–117-minute estimate without letting an infinite CPU loop hold memory indefinitely. Operators can increase both bounds; neither may be disabled or set to infinity.

Proposed deployment settings (not available in 0.2.0/0.2.1):

| Field | Default | Contract |
|---|---|---|
| `timeouts.kernel_build_no_progress` | `10m` | Positive finite duration, at least 30 s and no greater than the effective absolute build bound. |
| `timeouts.kernel_build` | `8h` | Positive finite cumulative build safety bound, at least the no-progress interval. |
| Host `resource_policy.kernel_build.max_duration` | `24h` | Maximum deployment absolute bound; larger explicit deployment values are refused, not silently clamped. A host may deliberately configure a larger finite ceiling. |
| Host `resource_policy.kernel_build.max_no_progress` | `1h` | Maximum deployment inactivity bound; larger explicit deployment values are refused. |

Use the existing typed duration syntax, deployment freezing and role `--set` mechanism; standalone host paths carry `host.`. Host ceilings are checked again at launch, like other current host policy. Resolve/freeze the selected build settings once per new attempt and report them. No dedicated timeout CLI aliases are necessary for this design. Sampling cadences, settle interval and scan bounds above are implementation constants, not another settings family.

`--initialize-timeout` and `timeouts.initialize` retain their meaning for non-build work on supporting peers; `timeouts.wake` does likewise. The request deadline continues to govern inference/request acceptance and pre-arm queueing, **not the lifetime of an armed build-aware operation**. This is an explicit minor-release change to today's coupled deadline model, not a reinterpretation of an old wire deadline.

For the new management launch contract, the controller derives the accepted queue/command deadline on its own clock, within current request policy. A client can shorten it but cannot enlarge it; bounded acceptance handles small clock lead without choosing a default equal to a strict client-clock acceptance ceiling. After arm, separate operation budgets replace that command's completion cutoff. Keep `deadline_ms`'s legacy meaning for legacy commands; a negotiated, versioned field selects the new semantics. The coarse execution envelope is non-build duration plus the finite build bound; no server, host, adapter, canary HTTP wrapper, switch timer or `start --wait` wrapper may still cancel it at the original request deadline. Queue time never consumes or extends a running build's budget; an unarmed queued Start can still expire normally.

A request for a building model is answered promptly, before forwarding, with **HTTP 503 `model_building_kernels`, `retryable: true`, `Retry-After: 5`**, and “The model is building kernels. The start is still running.” Retry-After is a polling hint, not an estimated completion time. A request already waiting for activation receives that answer at the next phase notification, bounded by its own deadline. Authentication, queue policy and caller cancellation remain effective; they do not stop an accepted activation. A request whose own deadline has expired retains the ordinary pre-forward activation-expiry response; it is never held for hours or revived by a later phase update. After forwarding, the existing non-retryable inference deadline/uncertain-work rules remain unchanged.

`start --wait` follows the durable operation, shows progress and waits through build time within these operation budgets. Ctrl-C, a disconnected CLI or a local wait limit detaches the observer; it does not submit Stop or report success. Another accepted Start while this operation is active attaches to/statuses the same work rather than spawning a compiler. A configured operator Stop remains the way to cancel it.

### 4. Stalls end the attempt, not ownership

I choose a new typed **`kernel_build_stalled`** for exhausted inactivity, and retain **`kernel_build_timeout`** for the absolute safety bound. The reason states the last measured output/CPU advance, elapsed inactivity, selected bound and observation completeness. If observations became unreadable, say “no progress could be observed,” not “the compiler did no work.” Unknown samples grant no progress or unbounded clock pause. Ordinary non-build expiry keeps its ordinary timeout classification. A typed cause remains in operation history even if pending cleanup becomes the current visible problem.

On either build failure, close dispatch and perform the same owned-group termination, grace, reaping and gone-proof settlement as today (SPEC §§6.3, 7.3 and 13.2). If cleanup is uncertain, keep the binding, endpoint/port/key, reservation and build-slot ownership, and show cleanup pending. No deadline proves memory free. Stop during a build uses current verified ownership and must not wait for either build bound; require `stop_during_initialize` for the extended contract.

The failed operation is terminal. No automatic retry is added. CapyCTL does not remove the engine's kernel cache; a new explicit Start, or later policy-eligible inference activation after verified cleanup, may reuse finished units if the cache remains writable and persistent. A new attempt cannot inherit a false Ready claim or skip admission. A surviving build is reconciled as the same attempt, never retried under a new ID.

### 5. Admission holds the startup charge and serializes possible builds

Keep the deployment's existing startup reservation throughout the build, including a whole-managed-pool solo-first-start reservation where applicable. Retain separate Ready allocations, LMCache owners and device/host-RAM accounting; compiler progress never grants memory credit. Build-contaminated samples remain excluded from reusable engine startup peaks under ADR 0014 A12. Report compiler peak/headroom separately rather than teaching the engine peak estimator that a compiler transient is ordinary steady memory.

I propose enforced **one startup build per physical compiler-memory pool**, not merely the current advice against simultaneous cold builds. On discrete GPUs, different cards on the same host still share the host-RAM compiler pool. On unified machines it is the shared unified pool. A pool identity cannot be inferred from a GPU's display name.

This exclusion covers builds managed by this controller, not arbitrary external compilers or another controller. Those remain outside use in fresh physical observations; CapyCTL cannot stop them or promise exclusive physical RAM merely by owning its own slot.

Detection after spawn is too late to prevent overlap. Acquire an exclusive **build-slot lease before arm** for every vLLM, SGLang or Python TensorFold launch-based start/wake, and conservatively for a custom launch whose build behavior is unknown. Do not rely on a previous Ready result or apparent warm cache to skip it. Known native adapters without startup compilation need no slot. Hold the slot through the full Initialize/readiness sequence and any uncertain cleanup, not only until a temporary compiler-free gap; an engine may build a second graph during warmup. This deliberately serializes even warm starts in those families. If later cache cooperation proves a no-build launch, it needs a separately tested optimization, not a guessed exception here.

Other starts queue before arm as `waiting_for_build_slot`, reason **`kernel_build_pool_busy`**, naming the active operation and elapsed build time in privileged status. They do not start compilers, evict victims or hold a newly acquired startup-memory reservation merely to wait for this slot. Existing retained/parked ownership stays charged. Their ordinary pre-arm queue deadline can expire; it is not extended by somebody else's build. Fair queue ordering and cancellation use the existing scheduler, not a polling loop holding a database transaction. A preexisting uncertain initializer keeps its slot until reconciliation proves it released.

The job limit remains mandatory. At launch, calculate it against fresh physical headroom, this model's future Ready charge, the free reserve and other owners' **unresident commitments**, without counting resident memory twice (SPEC §§7.2–7.3). Do not add a second 11 GiB-per-job deployment reservation on top of the unchanged startup charge or misdescribe the job estimate as an enforced memory cap. While a slot holder is initializing, do not admit new memory-consuming transitions on that pool that would spend its compiler headroom; already serving residents may continue within their admitted contracts. A one-job minimum still cannot guarantee the reserve; ordinary physical admission and overrun/cleanup rules remain necessary. Report the chosen jobs and whether they came from automatic policy or an explicit engine environment.

A build is not a new eviction permission. Plain explicit Start never gains implicit eviction; `--evict` and policy-authorized on-demand switching use existing victim selection and verified release. Select/evict only after the build slot can be acquired and re-evaluate fresh capacity afterwards. No extra victim may be evicted midway merely to speed compilation or raise its job count. Residents already evicted may remain unavailable for hours; status must show that cost. Cancellation or failure does not silently restore victims or retry the target.

ADR 0044's installation operation already has its own build owner and never implicitly evicts models. Its branch tests refuse installer admission while an Initialize is queued, active or unresolved (`capyctl-store/src/engine_install/tests.rs`, T58). Keep that conservative refusal. Add the reverse exclusion: an admitted/running/uncertain installation build on the pool blocks new launch-based startup slots. Acquire installation and startup exclusion atomically with their authoritative ledger checks, so neither can win a check-then-spawn race. An installer gets its existing refusal, not a new automatic retry; waiting Starts expose the installation as the blocker. A merely planned, unconfirmed installer is not running code and cannot reserve the pool forever.

### 6. Host/server contract and restart recovery

I propose negotiated capability **`kernel_build_phase_v1`**, under ADR 0017 §§2–3. Both ends must select it before any effect. It requires support for Stop during Initialize. Additive defaults preserve all old command digests; do not repurpose `launch_failure` or silently extend an immutable old `LaunchSingle` deadline.

The launch contract carries operation/attempt and binding identities, physical build-pool lease identity, non-build budget, inactivity limit, absolute build allowance and the explicitly selected deadline semantics. The host acknowledges the exact policy before arm. Host reports add a typed live startup observation keyed by operation, instance/member, generation, binding and engine boot/start identity, plus report sequence and host observation time. It contains phase, cumulative build/non-build elapsed, remaining budgets, last-progress age, observation completeness, selected jobs/source and nullable output/total/CPU/cache-byte counters with graph scope. Send phase changes promptly and coalesced scalar progress at most once per second; ordinary session reporting carries unchanged values. Freshness uses server receipt age, not subtraction of unrelated host/server wall clocks.

The server retains and projects these observations, excludes observed build time from its own start-expiry calculation, and accepts typed `kernel_build_stalled`/`kernel_build_timeout` as an alive outcome with cleanup still owed. Gone evidence remains a separate verified result. Stale, reordered, wrong-generation or wrong-binding reports cannot extend anything. Lost reports cannot make the server assume Ready or apply the legacy deadline to kill a valid build; show progress unavailable, preserve charges, use existing host-loss/reconciliation policy and the agreed finite envelope. The host continues local enforcement while disconnected.

| Peer combination | Contract |
|---|---|
| New server, older supported host without capability | Use today's request-bounded launch/diagnostic behavior with no phase or invented progress. Status says the separate build allowance is unavailable and advises a host upgrade. An explicit request requiring build-phase settings refuses `host_capability_missing:kernel_build_phase_v1` before any effect; never silently ignore its requested bounds. Default legacy fallback remains usable. |
| New host, older server | A newer minor host is refused by ADR 0017: upgrade the server first; surviving engines remain owned. Where an otherwise compatible server lacks feature negotiation, the host may execute only the legacy contract the server selected, never extend its deadline unilaterally. |
| Both supporting | Use the new budgets and observations for starts armed under this contract. An already armed legacy attempt keeps its original deadline through upgrade/reconnect; it is not retroactively extended. |

Persist the accepted timing policy, operation/binding/process and pool-lease identity, cumulative elapsed checkpoints, last-progress evidence and terminal cause in host/server journals. Scalar progress need not produce a durable event every second; phase changes and bounded **30-second checkpoints** suffice. Additive durable fields require a minor-release schema migration; old binaries must refuse that state normally. Do not change historical frozen timeout arithmetic, reinterpret a legacy pending snapshot, or promise binary-only rollback; preserve backups and the existing schema rollback rules. A new attempt from an older deployment revision can select the new default build policy without rewriting that revision's non-build window. Explicit new settings belong to a newly frozen revision.

After host, server or standalone restart, first reconstruct ownership and reservations with dispatch closed. Re-observe surviving process identities and current cache/build facts. A stored `building_kernels` label is history, not permission to replay Initialize, spawn an engine, reset a timer or claim progress. If the process is still building, resume the same operation and remaining allowance; if it is checking readiness, perform the fresh readiness proof permitted by recovery. Reconcile retained build slots before admitting another start.

Use persisted host boot identity and monotonic/boot-time checkpoints to include downtime conservatively in the finite operation envelope. Within the same boot, `CLOCK_BOOTTIME` can preserve elapsed time across role restart and suspend. Unobserved downtime gives no invented CPU/output advance: inactivity includes that gap until fresh progress is proved. A host reboot invalidates old process identities and requires normal gone/recovery proof, not reattachment by PID. Missing/corrupt timing evidence leaves the operation uncertain and charged for cleanup; it never creates a fresh eight-hour allowance. A server-only restart recovers policy and waits for the host's fresh observation, without reissuing launch. Repeated restarts cannot keep a stuck build alive indefinitely.

### 7. Status surfaces share the same observation

`status deployment` text and JSON, the web UI and Start's operation progress expose the same phase, elapsed time, remaining non-build allowance, jobs, output count/nullable total, last real progress age, safety bounds and observation freshness. Building is visibly not serving. Offer Stop according to actual state/authority; do not turn a stale report into a Ready checkmark. Keep privileged process/cache paths out of summaries; detailed host diagnostics remain behind their existing access boundary.

Amend ADR 0046's cached projection additively: add optional `startup` on instance and operation summaries and a `kernel_build_phase` projection capability. Safe fields are closed phase, elapsed/last-progress ages, nullable completed/expected outputs, scoped unit kind, jobs, observation availability/age and typed closed problem code. A deployment aggregates member/instance counts, never sums elapsed durations into a percentage. Exclude PIDs, paths, argv, environments, manifests and raw diagnostics recursively. The desktop endpoint/watch reads the existing controller cache only: zero new engine calls, `/proc` scans, filesystem walks or hardware samples caused by a desktop read. A fresh projection collection time never refreshes an old underlying build observation. Older desktop clients ignore optional fields and keep the ordinary initializing label; a client that requires detailed phase support checks the capability rather than inferring it from a null field. Closed stall/timeout reason/action text extends the same public vocabulary, not raw host messages.

### 8. Other lifecycle interactions and planned preparation

- **Switching and `--evict`:** the existing handoff turn must settle once the target activation is durably accepted; it cannot hold a request or the switcher's present 600 s turn for hours. The durable target operation owns its build slot/charge afterwards. A switch timeout cannot launch a duplicate, release the target, or evict more residents. Administrative cancellation remains prompt.
- **Restart-parked wake:** a respawn may rebuild after cache loss or an engine/toolchain change, so it receives the same observation and build budgets, with the existing wake duration as its non-build clock. Ordinary restore without a process launch gets no blanket build allowance. If an audited restore really triggers compilation, it needs the same pre-effect slot and negotiated observer, not an exemption because the operation says Wake. Wake uncertainty and owed cleanup retain accounting.
- **LMCache `auto`:** a building phase is not failure. Stalls and absolute build expiry are not connector failures and must not trigger the once-only connector-free retry or sticky disablement, in local or enrolled paths. Ordinary proven connector failure keeps its existing `auto` fallback; `required` retains no fallback. Preserve the configured cache owners until their own release is verified.
- **Groups:** each member reports its own build state and bounds; a group's Start waits for every member and the existing whole-group readiness proof. Acquire the complete set of physical pool slots atomically in stable pool order before any member arms; one member cannot hold one slot while waiting for another. Multiple ranks on one physical pool share one group build slot and one aggregate compiler-job budget, not J jobs per rank. Different hosts/pools may build concurrently. A member stall makes the attempt fail under normal whole-group cleanup; no partial group serves and no healthy member is automatically retried. Per-member elapsed/progress remains visible.
- **Held startup (proposed ADR 0047):** a held role initiates no build, prewarm or measurement, and does not acquire a new executable build slot to defeat the hold. Re-observation of a surviving owned compiler is allowed, as is verified Stop; the hold does not freeze that survivor. Authorization never resets its existing allowance. The standalone-only hold does not authorize remote group builds.
- **Advance admission answer (proposed ADR 0048):** add cached `kernel_build` facts: `needed: yes|no|unknown`, graph/cache identity and freshness, predicted jobs/source, nullable duration range and provenance. Only a matching known-missing build graph plus scoped evidence supports “A first start will build kernels: estimated 17–23 minutes with 5 jobs.” Use prior measured command work or a published scoped job-second range divided by predicted safe jobs, labelled an estimate and excluding loading/warmup; actual launch jobs are recalculated. Bind engine/dependency/toolchain/driver/device architecture, build flags, model/kernel graph, cache scope and job limits. No family-wide lookup from weight GB or the historic 97 alone. A Ready memory peak proves neither warm cache nor no-build. Missing/partial/stale facts say “May build kernels; duration unknown.” The query performs no probe, cache walk, build, source fetch or reservation. It reports pool blockers and the same current admission result without promising future admission.
- **Prebuild and “measure this model now”:** I recommend one explicit **prepare/measure deployment** action, not a separate compiler runner and not compilation at registration. It uses ordinary admission, optional explicit `--evict`, the protected Start/build/readiness path, then verified Stop; user inference dispatch stays closed throughout. It records reusable startup evidence only if the ordinary qualified measurement rules actually succeed, reports whether that evidence was recorded and whether the cache is persistent, and leaves no serving engine after verified completion. It must preview outage victims/cost and require the same explicit authorization as a real Start; an installation registration is not that authorization. A bare “prebuild” cannot promise complete kernels without model loading/warmup, and cannot replace measurement of the non-build loading peak. Command/UI spelling needs its own small interface design before implementation; this ADR recommends that single action, not a second partial build implementation. Ordinary Start remains sufficient to realize this ADR if preparation is not offered with the first implementation.

## What the operator sees

**Illustrative proposed output, not released commands, measurements or completion promises.** The 97-target denominator below is available only because this example assumes a matching complete current build graph.

```text
$ capyctl status deployment chat
chat: starting — building kernels (not serving)
Build: 79 / 97 outputs in current graph; 5 jobs (automatic)
Building: 12m 20s; last output 18s ago; compiler CPU advanced 1s ago
Non-build time: 35s used of 12m 20s; paused while building
No-progress limit: 10m; build safety bound: 8h
Observation: 1s old; engine cache reuse: unverified
Stop remains available. Other starts on this memory pool wait for this build.
```

When the total cannot be established, replace the progress line with:

```text
Build: 79 built; total unknown; 1 job (automatic)
Building: 44m; compiler CPU is advancing; no completion estimate available
```

Abbreviated illustrative JSON for the first example (identities and remaining fields are omitted here, not optional in host reports):

```json
{
  "startup": {
    "phase": "building_kernels",
    "build_elapsed_ms": 740000,
    "non_build_elapsed_ms": 35000,
    "non_build_budget_ms": 740000,
    "outputs_completed": 79,
    "outputs_expected": 97,
    "unit_kind": "compile_target",
    "scope": "current_graph",
    "jobs": 5,
    "jobs_source": "automatic",
    "last_output_age_ms": 18000,
    "last_cpu_progress_age_ms": 1000,
    "observation": {"status": "available", "age_ms": 1000}
  }
}
```

```text
$ capyctl start deployment chat --wait
Start accepted. Loading the model.
Building kernels: 3 built; total unknown; 1 job; elapsed 4m.
Building kernels: 19 built; total unknown; 1 job; elapsed 18m.
Kernel build settled. Checking model readiness; non-build allowance resumed.
chat: Ready.
```

A stall is an operation failure, not a claim that a later Start is forbidden forever:

```text
chat: start failed — kernel_build_stalled
No new output or compiler CPU progress observed for 10m (limit 10m).
Cleanup is pending; the model's memory is still reserved.
Check the host's compiler log, cache permissions and available memory.
After chat shows stopped, start it again; completed cache units may be reused.
```

A concurrent Start can instead show `waiting_for_build_slot — kernel_build_pool_busy`; it has not evicted anyone or begun compiling. If status is stale, show “Build progress unavailable; last observation 45s ago,” not a continuously advancing progress animation presented as measured work.

## Consequences and verification

A long, observable, progressing build can finish in one accepted attempt without consuming load/warmup time or keeping an inference request open. A pathological build can still fail the finite backstop; an unobservable build retains ordinary timing. This is not an unlimited success guarantee. The costs are longer retention of startup reservations, ports/keys and earlier eviction outages, serialized possible-build starts, host observation work, new protocol/journal fields and a real compatibility boundary. No memory limit, cache persistence or engine qualification is implied by progress.

Implementation must cite the governing SPEC requirement inline and tag acceptance tests, as required by AGENTS.md §§Documentation rules and Code conventions. Extend existing **T55** rather than take identifiers reserved by installation/desktop branches; related regressions carry T08/T24/T30 (lifecycle/recovery/stop), T14/T16 (admission and accounting), T15 (wake), T18 (groups/skew), T21/T23 (protected readiness and authorization). The design does not edit the acceptance matrix or claim these tests exist yet.

Before release, real-hardware evidence must cover **vLLM, SGLang and Python TensorFold, each on unified memory and discrete GPU plus host RAM**, for the exact supported engine/dependency/toolchain versions. Native TensorFold and llama.cpp need negative controls showing no automatic Python allowance. Record hardware/memory class, jobs/source, cache roots/permissions/persistence, graph identity/known-total basis, completed versus reused units, CPU deltas and observer gaps, longest single-unit span and longest CPU-silent interval, cumulative build/non-build time, minimum pool availability, compiler peak RAM, startup charge and time to protected Ready. Use cold/private caches without modifying existing installations; warm-cache comparison must prove reuse, not merely elapsed-time improvement.

Required scenarios, beyond deterministic tests:

1. **Single-attempt long build:** a cold one-job set that exceeds the old window, continues with CPU progress while outputs are silent longer than the inactivity default, then reaches protected Ready without a retry. Do not manufacture a native measurement by changing reported state. Measure scan overhead and both CPU and cache-observation completeness.
2. **Real stall and safety bound:** suspend only verified owned compiler processes or use an authorized equivalent bounded fault. Prove no output/CPU progress, `kernel_build_stalled`, prompt owned cleanup and retained charges until gone. Separately exercise a short configured absolute bound while CPU advances, and unreadable/missing observation controls. Check that a stopped observer cannot keep the build alive forever.
3. **Role restart mid-build:** restart host, server and standalone separately while the owned engine survives. Prove fresh re-observation, same attempt/binding, no second spawn, preserved non-build/build/inactivity budgets, retained pool exclusion and no inference before fresh readiness. Repeat restarts and test host reboot/identity mismatch and offline reporting without resetting the backstop.
4. **Concurrency and release:** two would-build starts on the same pool, including different discrete cards; a multi-rank/group launch with aggregate jobs; installation versus startup in both race orders. Prove queue reasons, no second compiler, no early eviction and no headroom stolen by another transition. Different physical pools may proceed independently. Check group failure cleanup for every member.
5. **Operator paths:** Stop during compilation, `--evict`/on-demand switching, request expiry and retryable build 503/Retry-After without request replay, restart-only wake after cache loss, LMCache `auto` without false fallback, held-start prevention, and every status surface with unknown totals and stale observations. Include a real enrolled host, an old-host fallback and explicit-capability refusal, plus accepted-operation continuity through CLI disconnect.
6. **Cache continuation and opaque builds:** cancel/expire then start again after verified cleanup with persistent and ephemeral/read-only cache variants. Record actual unit reuse. Test in-process-only compilation as an observation limitation, not a fabricated passing phase; document supported coverage per engine version before claiming the owner's one-start outcome.

CPU and Fake-engine tests are not qualification. No native engine, hardware or operational behavior is qualified by this documentation-only proposal.

## Alternatives considered

- **Raise the default Initialize window:** the closed proposal saturated 1800 s and still could not cover the one-job estimate. A blanket hours-long window also hides hung model loading and couples build preparation to inference request policy. Keep the present non-build formula and explicitly separate the clocks.
- **An engine/version allowance table:** kernel sets, hardware architecture, safe jobs, cache warmth and compiler versions vary. A table can supply a scoped advisory estimate, not a correctness deadline. It still cannot distinguish useful work from a sleeping compiler or represent an unknown total honestly.
- **Prebuild at engine registration:** registration lacks the model, graph, context and device-specific kernel set and is not permission to evict or load a deployment. It would add execution and memory risk to an inventory action, and still miss later JIT. Prefer the explicit prepare/measure action using Start's ownership path.
- **Only a fixed build total:** two hours barely exceeds the extrapolated one-job set and gives no evidence-based stall detection. An eight-hour backstop plus progress-sensitive inactivity is less likely to interrupt legitimate slow work while retaining finite ownership.
- **Treat process presence or cache bytes as progress:** a sleeping ninja or log writer could hold memory forever. Compiler CPU and completed attributable targets are the reset signals; bytes and presence remain diagnostics.
- **Release the build slot at each compiler-free poll:** a second start can begin just before the first enters another JIT graph. Pre-arm conservative serialization through readiness is slower for warm starts but actually enforces the one-build rule without engine cooperation.

## Owner approval questions

1. Approve the paused non-build clock with **10m inactivity, 8h cumulative build safety bound**, and the proposed finite host ceilings, subject to the real-machine timing evidence above?
2. Approve **pre-arm, one-pool serialization through readiness**, including warm-but-not-proven starts, the installation exclusion and potentially hours-long reservation/eviction outages without new automatic eviction or retry?
3. Approve **legacy behavior for older hosts by default**, with an explicit capability-required refusal when the operator requests the new build contract, rather than making a host upgrade mandatory for every Start?
4. Approve **one prepare/measure action rather than a standalone prebuild command**, with dispatch closed and verified Stop afterwards, as the recommended preparation interface to design separately?

## Sources

- [Issue 330 and live-check comment](https://github.com/edurdias/capyctl/issues/330); [PR 346](https://github.com/edurdias/capyctl/pull/346); [closed draft PR 335 and closure decision](https://github.com/edurdias/capyctl/pull/335). The preserved draft branch's `docs/changes/build-window.md` records the 190 s and 152 s sampled-unit maxima; its unmerged policy claims are not adopted here.
- [ADR 0014 A27](0014-deployment-engine-configuration.md#amendment-a27--kernel-build-timeout-diagnostic-2026-12-02-t55), [ADR 0017](0017-version-skew-and-capability-gating.md), [ADR 0023](0023-tensorfold-engine.md), and repository-relative implementation paths named above, inspected against the 0.2.0/main sources.
- Pending [ADR 0044](https://github.com/edurdias/capyctl/blob/feat/engine-install-spec/docs/design/adr/0044-engine-installation.md), [ADR 0046](https://github.com/edurdias/capyctl/blob/feat/desktop-status/docs/design/adr/0046-desktop-status.md), [ADR 0047](https://github.com/edurdias/capyctl/blob/docs/adr-boot-fence-and-admission-query/docs/design/adr/0047-held-standalone-start.md) and [ADR 0048](https://github.com/edurdias/capyctl/blob/docs/adr-boot-fence-and-admission-query/docs/design/adr/0048-start-admission-query.md). These branch links describe integration contracts, not already released features.
- The local `rc2-limits.md` study (2026-12-02), read for this proposal: compiler-contaminated memory samples are not reusable engine peaks; planned solo preparation/measurement uses ordinary admission and verified cleanup. It is not a published qualification receipt or a new measurement made for this ADR.
