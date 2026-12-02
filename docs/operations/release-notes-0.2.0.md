# CapyCTL 0.2.0

This is CapyCTL 0.2.0-rc.3, a release candidate for trying the changes below,
not a qualified final release. CPU and Fake-engine tests are not qualification.
The owner skipped 0.2.0-rc.1 on 2026-12-01: it was never published, its draft
was deleted and no tag exists. The 0.2.0 candidates share these growing notes.

During this cycle, builds of main ran on real engines on one GB10:
Nemotron 3.5 Super VL 120B and Inkling 2 Mini as managed deployments with a
fixed memory share (commit `678a5159`), checking admission, the engine's actual
share, readiness, requests and restart; both matched their published speed
and memory. Other checks covered an ordinary SGLang 0.5.22 deployment, the
log scrubber fix, the empty-file download fix on a real repository (the
download started correctly, but was not run to completion), and two extraction
models through a custom engine as a first pass. These checks do not qualify
this candidate or replace its live rows.

Since rc.2, this candidate fixes the first SGLang launch after a cold start
([#302](https://github.com/edurdias/capyctl/issues/302)), holds back the free
memory reserve when limiting kernel-build jobs
([#330](https://github.com/edurdias/capyctl/issues/330)), stabilizes the
fixed-share management test without changing production behavior
([#328](https://github.com/edurdias/capyctl/pull/328)), and explains checkpoint
sizing refusals without narrowing the counted files
([#332](https://github.com/edurdias/capyctl/issues/332)). The diagnostic names
the configuration guide without embedding a repository address
([#336](https://github.com/edurdias/capyctl/pull/336)).
Host profile and optional diagnostic text no longer disagree across roles
([#338](https://github.com/edurdias/capyctl/issues/338),
[#345](https://github.com/edurdias/capyctl/pull/345)).
Kernel-build deadlines now explain the observed compiler activity and allow
a fresh Start after cleanup
([#346](https://github.com/edurdias/capyctl/pull/346)).
Memory, configuration, request-deadline and lifecycle diagnostics, plus
stop-wait and engine-removal CLI behavior, address reported operator rough edges
([#341](https://github.com/edurdias/capyctl/issues/341),
[#342](https://github.com/edurdias/capyctl/issues/342),
[#343](https://github.com/edurdias/capyctl/issues/343),
[#344](https://github.com/edurdias/capyctl/issues/344),
[#347](https://github.com/edurdias/capyctl/pull/347)).

The certification campaign on rc.2 is in progress. Rows are passing on two
GB10 hosts; findings so far produced #330 and #332. This is partial coverage,
not qualification of rc.2 or rc.3, and does not replace this candidate's live checks.

## Remarks for people trying this candidate

- **Cold kernel builds can need several starts, not just one retry.** The
  automatic compile-job limit now holds back the build pool's Ready charge
  and free reserve and budgets 11 GiB per job (#330). It cannot guarantee the
  reserve when memory is scarce: it always permits at least one job, which
  can take about 10 GiB. Do not run concurrent cold builds on one pool.
  Fewer jobs make the first build slower. A GB10 SGLang 0.5.21 sample covering
  19 of 97 units extrapolated to 83–117 minutes at one job, 42–58 at two,
  17–23 at five and 8–12 at ten, before loading, graphs and warmup. These
  are estimates, not measured full-build times or startup guarantees; a
  different two-job kernel set completed below that estimate.
- **A build deadline is a failed start, not automatic continuation.**
  Local vLLM/SGLang and Python TensorFold starts can report
  `kernel_build_timeout` when the last poll observes a compiler in the owned
  process group at expiry. This is not readiness or proof of progress;
  in-process compilers and builds ending before expiry can be missed.
  After owned cleanup is proven, run `capyctl start deployment <name>` again.
  Finished units can be reused only if the engine cache is writable and
  persistent; unfinished units restart. The failed operation never relaunches,
  and LMCache `auto` does not retry this observed timeout without its connector.
  Normal on-demand activation may start it again and may release neighbouring
  models again to make room. A wake keeps `wake_uncertain`; its journal and
  owning-host log retain the observation even when the owed Stop replaces the
  UI hint. An enrolled server still reports a generic launch failure; inspect
  the host role log for the build diagnostic. After rolling back to an older
  binary whose retry whitelist refuses Start, explicitly Stop, then Start.
- **Set the start window and the host deadline together.** Use
  `timeouts.initialize` or `--initialize-timeout` for a start and
  `timeouts.wake` for wake. The host's
  `resource_policy.queue.request_deadline` defaults to 1800 s and is capped at
  3600 s; it must allow the requested window. Raising it also raises the
  inference-request waiting bound. Change role settings in the role document,
  or with `--set path=value` on the role start, then restart the role; `--set`
  is not a deployment-field override. Validation now names the exact field,
  supplied value and allowed range or relationship. An explicit `MAX_JOBS`
  in the engine environment bypasses the automatic budget: use it only on
  a known-idle host with room for Ready allocations, reserve and compilers.
  See [first-start guidance](../operations/configuration.md#first-start-kernel-builds).
- A first start of a new model on a discrete GPU may now refuse with
  `startup_requires_empty_host` while another model is resident, once per model
  on each machine. It applies when the model has no startup measurement on that
  machine and its estimated loading peak in host RAM exceeds the system managed
  limit (by default half of RAM): for example a 10 GB checkpoint is estimated at
  25 GiB with vLLM's default loader or SGLang, 37.5 GiB with vLLM's eager loader,
  and 4 GiB with llama.cpp's default mapping. After an upgrade from 0.1.12 it
  applies once to every such model, because earlier startup measurements are kept
  but not reused for admission. `capyctl start deployment <name> --evict`, or a
  request for the model, releases the other models through normal cleanup; a
  deployment that declares its measured budgets in `resources` is not affected.
- A new connection is opened per request on both inference hops. This adds
  connection setup cost; uncertain work is not replayed. In a micro-benchmark
  against a trivial local server the cost was about 0.5 ms per hop (3.4 ms at 64
  concurrent requests). Between a server and a host on another machine, default
  Linux settings sustain roughly 470 new connections per second per pair before
  ephemeral ports run out; sustained higher request rates need batching (for
  embeddings) or more than one host.
- **Checkpoint copies are explained, not automatically excluded (#332).**
  A source carrying several weight formats can still receive
  `checkpoint_unusable`. Its sizing refusal prints the operands and can
  identify files outside a safe root index, without claiming the engine
  ignores them. Select the files the engine needs with
  `model.source.huggingface.files`; for local or HTTP sources, remove unused
  copies from the model directory or adjust memory limits. See
  [Selecting model source files](../operations/configuration.md#selecting-model-source-files).
- **Upgrade the server before the hosts (#338).** New custom-engine versions
  accept printable ASCII, including spaces and `+`; new non-ASCII versions
  are refused locally with the field and character. Existing registrations
  keep loading on standalone; a host skips unpublishable registrations with
  their file and recovery instructions. Older candidate readers can refuse
  spaces or Unicode. Invalid optional process and memory-source diagnostics
  are dropped rather than taking down attachment or republishing; invalid
  identity, protocol and non-optional inventory still fail closed.
- **Request deadlines now have a distinct answer (#343).** A forwarded
  request missing its deadline returns HTTP 504 `deadline_exceeded` before
  headers, or a typed SSE error on an already-open chat stream. It is
  `retryable: false`, sends no `Retry-After`, and is not proof that the engine
  did no work or has stopped. Disable automatic client/proxy retries while
  cancellation settles; work is not replayed. On enrolled hosts the independent
  900-second response-head bound can fire first, still giving HTTP 500
  `engine_error` with uncertain work. Deadlines before forwarding retain
  `429 queue_full` for a slot and `503 unavailable` for activation.
- **CLI recovery messages are more specific (#341–#344).** Small memory
  amounts no longer round to zero GiB; fractional bytes suggest an integral-MiB
  alternative without silently rounding an allocation. `stop deployment
  <name> --wait` exits nonzero before submitting: stop asynchronously and
  inspect status instead. Engine removal accepts `--yes` as a no-op and
  remains direct; custom registration still requires its existing consent.
  Repeated operator starts distinguish `deployment_already_running` from
  `runtime_retained`, and a retained deployment name gives retry, replacement
  or deletion commands.
- **Embeddings are not yet confirmed by this campaign.** Certification rows
  are still in progress. Two findings are diagnosed: llama.cpp's tokenizer
  for BERT-family models makes vectors for text in some scripts, including
  Korean and Hindi, differ from the reference; and small embeddings models
  need larger memory reservations than they use on unified-memory machines
  because the planner sizes them like chat models. The over-limit refusal
  finding is recorded separately. The three "certified" labels on embeddings
  status are not yet confirmed by this campaign.
- **The store schema is unchanged from rc.2.** A database opened by rc.2
  or rc.3 cannot be opened by 0.1.12 again. Do not upgrade state you cannot
  afford to re-initialise.
- **Still owed live:** GPU checks of #302's first retained SGLang start after
  reboot or a new container and #330's cold-build reserve, job count, compiler
  memory and time to Ready, plus native observation/cleanup/cache-continuation
  checks for the build-timeout diagnostic. Reports from a setup that previously
  showed #302 are welcome on that issue. The rc.2 campaign remains partial;
  CPU and Fake-engine tests are not qualification.
- **What to report:** the command and its output, `capyctl --version`, engine
  name and version, and a failed deployment's status output. For a cold-build
  timeout include the role-log diagnostic, compile-job count, configured start
  window and host request deadline, and whether the cache is persistent.

## Known limits of this candidate

- No 0.2.0 live row has been run on rc.3. The rc.2 campaign is still in
  progress; its results must be reviewed before final qualification, including
  embeddings, LMCache, OpenTelemetry, TensorFold's compiled release, extraction
  and the two-host checks. Prior CPU checks do not establish native coverage.
- Live GPU checks of #302 and #330 are still owed: a retained SGLang deployment's
  first start after a reboot or new container, and a cold kernel build measuring
  the automatic job limit, compiler memory, reserve and time to Ready.
- The remaining live checks for stopping during loading, the discrete
  first-start charge, host body limits, LMCache through sleep, transport,
  embeddings restart comparison and SGLang fixes must be reconciled with the
  in-progress campaign before the final release.
- vLLM 0.33.0 and 0.34.0, llama.cpp v0.9.0 through v1.1.0, TensorFold 1.2.6
  and 1.3.7, and LMCache 0.5.7 and 0.5.8 are audited, not qualified.
- TensorRT-LLM is held out of 0.2.0 and refused by name with
  `engine_unavailable_in_release:tensorrt_llm`.
- LMCache 0.5.8 cannot be installed beside vLLM 0.34.0: their OpenTelemetry
  dependency bounds do not overlap. vLLM 0.34.0 is supported without LMCache.
- Embeddings status shows three engine versions as "certified"; those claims
  must be confirmed or corrected against the completed live campaign before
  the final release.
- The store schema moves forward. A database opened by this candidate cannot
  be opened by 0.1.12 again. Do not upgrade state you cannot afford to
  re-initialise.
- The reserve-aware build-job limit can make the first kernel build slower.
  With little spare memory it can exceed the start window several times;
  cached finished units may help later starts, but reuse is not guaranteed. Raise
  `timeouts.initialize` or use `--initialize-timeout`, with a `request_deadline`
  that allows the longer window. An explicit `MAX_JOBS` bypasses the automatic
  budget; use it only on a known-idle host with enough memory. Even one job can
  take about 10 GiB, so the minimum of one job cannot guarantee the reserve.
- #332 is explained, not yet narrowed: checkpoint sizing still counts every
  recognized weight file, including alternative-format copies. Select the
  engine's required files with `model.source.huggingface.files`; for local or
  HTTP sources, remove copies the engine does not load from the model directory
  or adjust memory limits. The live recipe check remains owed.

## New features

- **Typed extraction as an engine capability.** Engines or patched engines
  registered with `api: extractions` answer typed `fields` at
  `POST /v1/systemone`, with declared field types, fixed readiness and durable
  startup evidence. Existing built-in adapters remain unsupported until they
  implement and qualify the contract. Text-layer PDF evidence is checked without
  converting documents in CapyCTL. Media support is engine-specific, not implied
  by readiness ([Extraction models](../guide/deploy.md#extraction-models),
  [Extraction requests](../guide/requests.md#extraction-requests)).
- **Embeddings.** Serve the OpenAI embeddings contract on supported engines,
  with typed readiness/wake checks and streaming answer validation. Native
  qualification remains pending.
- **Context-sized LMCache pools.** Automatic pools follow the model's context
  and available host KV room; uncertified required setups warn instead of being
  refused. Parking configurations use engine-driven transfer, with live
  certification still required.
- **Optional distributed tracing.** Configure a role's OTLP endpoint to trace
  request and lifecycle work, with optional supported-engine spans. Tracing is
  off by default; its engine options and environment names are now reserved.
- **TensorFold's compiled release.** The native engine path is implemented
  alongside its Python line, but remains uncertified.
- **Configured inference limits.** Router concurrency follows the deployment;
  small vLLM deployments can derive reservations below 75% of a discrete GPU;
  SGLang graph phases can be controlled independently, and upgraded hosts refuse
  editable SGLang before launch when the server accepts that refusal.
- **Upgrade safety.** The integrated schema advances to v66. Conflicting
  pre-release databases are refused with recovery guidance; preserve them
  and never edit their stamps.

- **A web UI.** A standalone role and a server now serve a web UI at `/ui/` on their
  management address: the Overview shows each host's memory split by the models holding
  it, and each model's state, reserved memory and live readings (time to first token,
  tokens per second per stream, requests in flight and waiting, KV cache fill); start,
  park, wake, stop and delete models, with a **Why?** panel when one fails; add and edit
  deployments with a memory fit check; manage engines, hosts, invitations and model copies;
  and chat with or test a model in the playground. On a phone the sections sit in a tab
  bar. Sign a browser in with `capyctl open ui`, which prints a one-time link and a
  QR code ([The web UI](../guide/web-ui.md)). The management listener stays on loopback
  unless you set `remote: true` (`--management-remote`, `CAPYCTL_MANAGEMENT_REMOTE`); from
  another machine only a signed-in browser is accepted, and `public_address` names the
  address for sign-in links, for example behind a TLS proxy
  ([network access](../operations/network-access.md#web-ui-off-the-machine)). The store
  moves to a new schema version, so an older binary refuses it; revoke all sessions after
  restoring a state backup ([data retention](../operations/data-retention.md#web-ui-sessions-and-sign-in-links)).
- **Registered engines now live in the role's state directory** (for example
  `/var/lib/capyctl/host/engines.yaml`), so an installed service can add and remove engines
  from the web UI. The first time it runs, a role copies an existing `engines.yaml` (and
  `custom-engines.yaml`) there by itself, and from then on reads only its copy. The old file
  is left as it was, so an older release still finds it; delete it once nothing else uses it
  ([install](../operations/install.md)).
- **TensorRT-LLM is unavailable in 0.2.0 and returns in 0.2.x.**
  Its required single-process mode leaves `/metrics` iteration statistics
  empty in 1.2.1 and 1.4.0rc3, preventing KV-pool proof. Registration,
  configuration, deployment admission and launch refuse
  `engine_unavailable_in_release:tensorrt_llm`. Saved profiles are skipped
  with a named warning; other engines continue. Use another engine in
  0.2.0. The implementation and stored/protocol values remain readable.
  Store schema v66 preserves the authenticated source publication separately
  from the runnable approved profiles, so later deployment attempts retain
  the same refusal reason.
- **Host publication refusals identify the invalid field.** A host reconnecting
  after a refused resource policy reports its validation code and field instead
  of only saying that the controller closed the session.


## Engines

- **vLLM 0.33.0 keeps launch controls private.** Its sleep backend and watchdog configuration are reserved, including inverse boolean aliases. Installation instructions name 0.33.0; it remains `CUSTOM yes` pending live qualification.
- **llama.cpp v0.9.0 compatibility.** Recognizes v0.7.0 and v0.9.0 tag builds, refuses tunnel and router controls, and documents v0.9.0 installation. MiniCPM OCR decisions remain unsupported; native qualification is pending.
- **TensorFold native 1.2.6 compatibility.** Adds archive installation instructions, reserves the Unix-socket listener and refuses disk-cache and spill options under zero retention. Native qualification remains pending.
- **New vLLM launch controls stay protected.** vLLM 0.34.0 is source-audited,
  not live-qualified. Drafter head quantization in speculative configuration
  is allowed with the existing host approval. SGLang 0.5.22 no longer shows
  a custom-version warning, based on recorded live runs.
- **llama.cpp 1.x compatibility audit.** Recognizes v1.0.0 and v1.1.0 builds, fixes dev-version comparisons, supports the exact FP8 KV-cache type, and refuses shard, tool/proxy and persistent-cache options that bypass CapyCTL's ownership boundaries. Native qualification remains pending.
- **TensorFold native 1.3.7 audit.** The newest compatibility target keeps
  CapyCTL's listeners, model identity, memory cap and zero-retention rules
  closed against the release's new options. Installation instructions cover
  checksum-verified aarch64 and x86_64 archives. Native 1.3.7 remains
  uncertified until its recorded live checks pass.

## Memory

- **See outside GPU holders.** Other use now lists outside processes by name, PID and GiB on hosts supporting the optional `outside_gpu_processes` capability. Another CapyCTL is identified by its state directory when available; long lists show the total for the remaining holders. This is read-only information, not a way to stop another process. Names and state-directory paths are visible to authenticated management clients and signed-in browsers; environments and other command arguments are not exposed.
- **Startup measurements distinguish model content and resolved launch layout.** Matching deployment revisions can share measured peaks without sharing readiness. Older measurements remain visible as legacy history but are no longer reused for admission.
- **Run recipes with an exact memory share.** vLLM and SGLang deployments can set `engine_config.memory.share` instead of byte grants. CapyCTL retains admission accounting, refuses conflicting grants and raw flags, and stops a start whose sampled peak exceeds its charge. Fixed shares require an explicit context and do not promise a constant native KV pool.
- **Inkling2 looped models get explicit SGLang accounting.** Context fitting
  distinguishes physical layers from visit caches, includes sliding-window
  KV, convolution state and the bundled draft, and refuses layouts it cannot
  account for. Use explicit Inkling parsers and restart-only residency;
  fixed-share pool capacity stays visibly unknown until observed. Protected
  runtime API compatibility is implemented; live qualification remains owed.
- **Discrete first starts account for loader host RAM.** Unmeasured deployments on automatic Python loaders no longer start with only the flat host overhead charged; eager vLLM gets its larger loader allowance. An estimate above the system limit runs alone, reserving the whole system limit until Ready; later starts use the measured peak and still name the limit to raise when it cannot fit. This changes an unmeasured discrete deployment's first-start charge on upgrade. llama.cpp mmap, measured peaks and unified-memory charges retain their existing accounting.
- **Waiting starts include checkpoint sizing.** After deploying a discrete model with a declared request, `start --wait` waits for the host's size walk within the existing start deadline instead of immediately returning a retryable refusal. Instance starts and `deploy --activate --wait` do the same; a start without `--wait` remains immediate.
- **LMCache 0.5.8 source recognition.** Recognizes the release's relocated salted
  IPC key without relaxing the salt or sleep guards. The installation guide
  explains its dependency conflict with vLLM 0.34.0. This audit certifies no
  engine combination.

## Requests

- **Declare extraction inputs.** Custom extraction manifests can restrict accepted
  sources with `inputs: [text, image, pdf]` or any non-empty subset. Existing
  manifests still allow all three. Model discovery lists the effective input
  kinds, and requests using an undeclared kind receive `input_unsupported`
  before the model starts.

## Models

- **Choose a drafter explicitly from recipe evidence.** Read and validate a local
  `drafters.yaml`, compare only its measured scopes, and generate an ordinary
  deployment from a named entry after host-policy checks. `speculation: off`
  declares real plain generation and rejects conflicting speculation settings.
  Missing baselines remain unknown; a speed gain never grants quality approval.

## Fixes

- A deployment left queued after a memory-admission refusal can start after its configuration is replaced with one that fits. Obsolete queued starts are cleaned up without discarding uncertain ownership, and stale lifecycle refusals no longer suggest that the resource policy is unavailable.
- **GPU memory and host RAM are shown apart.** `capyctl list hosts` has separate `GPU` and `RAM` columns, and the web UI's Overview reports GPU memory free and host RAM free separately. Before, they were added together, so a 16 GB card beside 61 GiB of RAM showed as 77 GiB. On a unified-memory machine such as a GB10, the single shared pool is shown as GPU memory and labelled unified.
- **Custom extraction engines recover after a standalone role restart.** Retained engines can pass their fresh readiness probe and resume dispatch without being stopped and relaunched. The probe uses only an input kind accepted by the engine's frozen manifest.
- **Standalone starts after small reboot memory changes.** Percentage and automatic memory limits follow the capacity observed at the current start without discarding server state. Explicit byte limits that do not fit are still refused, now with the domain, limits, capacity and exact excess in the error. Policy update events include the observed capacity and the old and new limits.
- **Container-aware kernel compilation.** Automatic engine compile-job limits now use cgroup-v2-aware available memory, including ancestor limits and reclaimable page cache. Explicit `MAX_JOBS` overrides still win.
- **Newer SGLang builds can launch safely.** Protected startup accepts both released and newer argument layouts while keeping gRPC, sidecars and alternate frontends disabled. The pinned PR build is supported for launch but remains unqualified until its live check.
- **SGLang access logging.** Protected log scrubbing preserves access formatter arguments, avoiding logging-error tracebacks on metrics scrapes and requests while retaining credential redaction.
- **Fixed memory shares use physical unified-memory capacity.** Lower unified managed limits no longer shrink the basis of `engine_config.memory.share`. Startup availability remains a fit check, not the share's denominator. A tighter cgroup that the engine's host-wide memory profiler cannot safely honour is refused with `fixed_share_total_exceeds_ceiling`; discrete card accounting is unchanged.
- **Declare a measured peak for a fixed share.** With `memory.share` and `memory.startup`, CapyCTL charges the measured peak plus device/communication allowances in both startup and Ready, without stacking conservative estimates on top. It holds the engine to that charge, refuses impossible declarations and stops a startup that exceeds it. Undeclared peaks keep their existing conservative accounting.
- **Fixed-share SGLang deployments can start with a smaller declared peak.** Protected startup now recognises the declared startup charge instead of requiring it to cover the conservative pool estimate. Numeric shares and startup-overrun checks are unchanged.
- **Remote downloads accept empty files.** A pinned repository containing an empty file no longer fails while renaming a nonexistent partial file. Source failures now explain the operation, relative object and safe error category in status, logs and the CLI.
- **Fixed memory shares follow standalone reboot capacity.** Restarting an unchanged standalone role now resolves fixed-share deployments against the memory present at startup, without requiring a configuration edit. Separate-server deployments refuse a changed memory total with both totals and instructions to deploy again, rather than incorrectly blaming a tighter cgroup.
- **Offline fixed-share validation distinguishes unknown fit from invalid configuration.** A host document without observed physical memory no longer makes a valid deployment invalid; validation names the checks still required at deploy.
- **Tighter memory limits refuse fixed shares earlier.** A standalone role refuses submission before queueing, with instructions to run outside the tighter limit or let the engine size itself. Remote host admission refusals remain terminal and actionable.
- **Stop a model while it is loading.** An accepted stop immediately disables
  automatic activation and terminates the engine as soon as its recorded
  ownership is verified, without waiting for readiness. The CLI explains a
  deferred stop, including when an older host must finish initialization first;
  memory remains counted until the engine is verified gone.
- Inference requests use a new connection per request on both forwarding hops,
  avoiding expired idle sockets without replaying uncertain work. This adds
  connection setup cost on both hops; configured bounds remain unchanged.
- Large inference uploads no longer hit an implicit 30-second TCP deadline
  while an engine temporarily stops reading. Explicit bounds are unchanged.
- Failed inference sends record content-free transport diagnostics; embeddings
  failures also identify answer-transfer and validation phases. Diagnostics
  stay in role logs, not the web event stream, and remain content-free under
  zero retention.
- **Embedding models are checked after a restart.** Before serving requests again, a restarted model must match its retained reference vector. The original baseline is preserved, and the event stream reports the comparison without recording vector contents or input text.
- **LMCache 0.5.7 source compatibility.** Installation checks recognize identity-backed salts and SGLang’s key factory only when each hop preserves cache isolation. This does not certify an engine version.
- **LMCache sleep safety.** An engine known to erase its external cache on sleep refuses required LMCache or disables automatic caching. Engine-driven caching no longer reserves GPU KV that the server never mapped.
- **Prompt enrolled-host refusals.** Required LMCache admission failures settle without dropping the host session.
- **Preserve compatible caches through sleep.** Recognized vLLM and SGLang implementations retain the external store while releasing local KV. Adopted local wake paths verify unchanged checkpoint contents before restoring allocations. Compatibility guards do not certify any version; LC13–LC16 remain owed.
- Fix SGLang decision-model startup when the checkpoint selects its native embedding execution mode; the deployment still serves the decisions API.
- Fix false SGLang missing-capability reports by using the selected CUDA toolkit for registration and admission probes without inheriting the ambient environment.
- Refuse SGLang external cache linker overrides even with host approval, and document the unverified noneditable 0.5.23 installation recipe.
- Let enrolled hosts register printable SGLang display fingerprints so editable installations reach the existing early refusal instead of an authorization loop.
- **LMCache cleanup after stop.** Removes proven-owned CPU shared-memory
  segments and stale FD-channel sockets without deleting another instance's
  resources. Documents the FD channel's local-user risks and when to disable
  LMCache.
- **Larger uploads through enrolled hosts.** Host ingress now follows the router's request-body bound, 64 MiB by default, instead of rejecting valid uploads above 8 MiB. All inference kinds share a bounded host body budget, with a 512 MiB configuration ceiling. Older peers keep the 8 MiB host limit; oversized uploads receive HTTP 413 `request_too_large` naming the applicable limit rather than an engine-rejection error. Request content retention is unchanged.
- **The first SGLang launch after a cold start uses the current GPU inventory (#302).** Kept deployments and adopted restart-parked wakes no longer assert a previous boot's digest. New embedded launches refuse changed physical GPU identities, and placement failures and empty boot inventory publications explain what to check.
- **Kernel builds budget for the host's free memory reserve.** The automatic limit holds back the build pool's Ready allocations and current reserve, and budgets 11 GiB per job instead of 8 GiB. Discrete-GPU hosts include the engine's host-RAM allocations. Fewer jobs can make a first compile exceed the Initialize deadline; raise `timeouts.initialize` or use `--initialize-timeout` with a sufficient `request_deadline`. An explicit `MAX_JOBS` still wins; use it only on a known-idle host with enough memory. Launch logs show the arithmetic.
- **Checkpoint sizing refusal explained, with a documented remedy (#332).** Refusals print the memory operands and, when a safe root index is available, identify weight files outside its named shards. The configuration guide explains how `model.source.huggingface.files` selects the files an engine needs. Weight counting is unchanged; automatic narrowing remains a follow-up.
- **Checkpoint sizing guidance names the documentation without a repository address.** The refusal points to "Selecting model source files" in the configuration guide (`docs/operations/configuration.md`); memory accounting and the file-selection remedy are unchanged.
- **Host profile and diagnostic text no longer disagree across roles.** Custom versions keep printable punctuation such as `+`; new non-ASCII versions are refused locally with the field and character. Existing registrations keep loading on standalone; hosts skip unpublishable registrations with a named file and recovery instruction. Invalid optional process and memory-source diagnostics no longer reject attachment or republishing, including from older hosts. Invalid handwritten publication fields fail locally with an explanation.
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
- **Readable memory quantities:** small shortfalls use MiB, KiB or bytes instead of zero GiB; managed-limit suggestions are printed only when the current snapshot proves them admissible and the setting is settable; reported by a user (#341).
- **Actionable configuration errors:** resource-control validation names the field, supplied value and allowed range or relationship; reported by a user (#342).
- **Typed request deadlines:** forwarded requests that miss their request deadline return `deadline_exceeded` with HTTP 504 before headers, or a typed error on an already-open chat stream, without releasing uncertain work or replaying it; reported by a user (#343). Enrolled-host ingress retains its independent 900-second response-head bound: if it fires first, the router still reports 500 `engine_error` and uncertain work. No `Retry-After` is sent for request deadlines; clients must disable automatic retries while work is being cancelled or settled.
- **Stop-wait guidance:** `stop deployment --wait` refuses before submitting, explains asynchronous stopping and gives the status command, with a nonzero exit; reported by a user (#344).
- **Engine removal flag:** removal accepts `--yes` as a no-op and remains direct, without a new confirmation requirement; custom-engine registration keeps ADR 0031's existing consent rule; reported by a user (#344).
- **Integral memory hints:** fractional-byte quantities suggest an integral-MiB alternative computed from the value, without silently rounding allocations; reported by a user (#344).
- **Accurate repeated-start refusal:** operator starts identify instances recorded as running rather than needing runtime cleanup, in text and JSON; on-demand inference starts retain their previous behaviour. A healthy sibling no longer masks a different sibling's capacity or eligibility refusal; deferred-start recording and admission are unchanged; reported by a user (#344).
- **Retained-name recovery:** a name held by an earlier failed deployment is identified with commands to retry, replace or delete the existing deployment; reported by a user (#344).

Follow-up: extend retained-name recovery guidance to a failed deployment that holds only a route, not the requested name. Stop-wait rejection remains a CLI usage error (including under `--json`), consistent with other unsupported usage; it does not submit an operation.

Follow-up from the second review: distinguish whole host-RAM reserve from remaining device reserve, align near-unit CLI/web precision, document suspended-deployment hint changes and the instance-hint prerequisite, remove the unused remove-command consent field, drain terminal-test output concurrently, and refine pending-restart and deploy-activation wording. These do not change inference admission or retained-work accounting.

