# CapyCTL 0.2.0

This is release candidate 1 of CapyCTL 0.2.0, intended as a GitHub pre-release.
The code passed the CPU checks. CPU and Fake-engine tests are not qualification.
The live rows required by these features have not been run: embeddings EM1–EM9,
LMCache LC12–LC18, OpenTelemetry OT1–OT11, TensorRT-LLM's TR rows, TensorFold's
compiled release TF1–TF14, the complete extraction gate T50, and the live checks
of the fixes merged since 0.1.12. Nothing in this candidate is qualified by those
checks.

The store schema moves forward. A database opened by this candidate cannot be
opened by 0.1.12 again. Do not use it on a machine you cannot afford to
re-initialise.

TensorRT-LLM's place in the final 0.2.0 release is undecided. Environment approvals
recorded only on a live branch, issue #244 and PR #235 also remain undecided.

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
- **More engine paths.** TensorRT-LLM single-GPU, restart-only chat and
  TensorFold's compiled release alongside its Python line are implemented but
  uncertified. TensorRT-LLM's place in the final 0.2.0 release remains undecided.
- **Configured inference limits.** Router concurrency follows the deployment;
  small vLLM deployments can derive reservations below 75% of a discrete GPU;
  SGLang graph phases can be controlled independently, and upgraded hosts refuse
  editable SGLang before launch when the server accepts that refusal.
- **Upgrade safety.** Main's browser-auth migration remains v59 and the
  integrated schema advances to v63. Conflicting pre-release databases are
  refused with recovery guidance; preserve them and never edit their stamps.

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


## Memory

- **See outside GPU holders.** Other use now lists outside processes by name, PID and GiB on hosts supporting the optional `outside_gpu_processes` capability. Another CapyCTL is identified by its state directory when available; long lists show the total for the remaining holders. This is read-only information, not a way to stop another process. Names and state-directory paths are visible to authenticated management clients and signed-in browsers; environments and other command arguments are not exposed.
- **Startup measurements distinguish model content and resolved launch layout.** Matching deployment revisions can share measured peaks without sharing readiness. Older measurements remain visible as legacy history but are no longer reused for admission.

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
