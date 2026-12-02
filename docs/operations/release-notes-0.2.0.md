# CapyCTL 0.2.0

This is CapyCTL 0.2.0-rc.2, a release candidate for trying the changes below,
not a qualified final release. The code passed the repository's CPU checks and
the full local suite. CPU and Fake-engine tests are not qualification.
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

## Known limits of this candidate

- No 0.2.0 live row has been run on this candidate: embeddings EM1–EM9,
  LMCache LC12–LC18 including LC13U–LC16U, OpenTelemetry OT1–OT11,
  TensorFold's compiled release TF1–TF14, the extraction gate T50 and the
  two-host rows remain owed.
- Live checks are also owed for the changes merged since those real-engine
  checks: stopping during loading, the discrete first-start charge, the host
  body limit, LMCache through sleep, transport fixes, the embeddings restart
  comparison and the SGLang fixes.
- vLLM 0.33.0 and 0.34.0, llama.cpp v0.9.0 through v1.1.0, TensorFold 1.2.6
  and 1.3.7, and LMCache 0.5.7 and 0.5.8 are audited, not qualified.
- TensorRT-LLM is held out of 0.2.0 and refused by name with
  `engine_unavailable_in_release:tensorrt_llm`.
- LMCache 0.5.8 cannot be installed beside vLLM 0.34.0: their OpenTelemetry
  dependency bounds do not overlap. vLLM 0.34.0 is supported without LMCache.
- Embeddings status currently shows three engine versions as "certified"
  while their live rows are still owed. Those claims will be confirmed or
  corrected by the rows before the final release.
- The store schema moves forward. A database opened by this candidate cannot
  be opened by 0.1.12 again. Do not upgrade state you cannot afford to
  re-initialise.
- A first start of a new model on a discrete GPU may now refuse with
  `startup_requires_empty_host` while another model is resident, once per model.
- A new connection is opened per request on both inference hops. This adds
  connection setup cost; uncertain work is not replayed.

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

