# CapyCTL 0.2.1

CapyCTL 0.2.1 is a patch release with fixes and two small additions for people
running CapyCTL under a supervising process: ownership before startup writes,
and a read-only state preflight.
Upgrade is a binary replacement: the wire protocol definitions, store schema
and migration sequence (stamp 66), lock paths and lock formats are unchanged
from 0.2.0, so a store opened or created by 0.2.1 can be opened by 0.2.0 again.

## Remarks for people upgrading

- **Check host settings before upgrading.** Run
  `capyctl validate config --file <file>` on the role document.
  When a host document has a `resource_policy` block, startup now checks its
  whole published document, including resource and queue ranges. Invalid
  settings refuse startup with exit 2 instead of leaving the host running
  without a session and repeatedly reconnecting. Fix the document and start
  the service again. A document without that block keeps its previous
  startup behavior. Engines left running before a bad edit are not stopped
  by this refusal; they remain unattended until the host starts again.
- **Configuration errors now stop service restart loops.** An out-of-range
  server, host or standalone role setting exits 2 as `invalid_config`,
  where it previously exited 13. The shipped service units do not restart
  on exit 2. Update scripts that matched the old exit code. The message names
  the field, value and allowed range or rule; genuine internal faults still
  use exit 13.
- **A second start on a state directory already in use now writes nothing.**
  Stop the old role before replacing the binary, and upgrade every process
  that might start that role: an older binary still has its old ordering.
  Never delete a lock file to clear an owner; process exit releases the lock.
  For a single start, these three differences also apply:
- **Missing parent directories are private at creation.** Startup creates each missing lock-parent level at 0700 instead of leaving parent modes to the process umask.
- **Permissions that prevent lock access need an explicit repair.** Run the refusal's exact `chmod u+x` or `chmod u+w` command before retrying; 0.2.0 repaired these standalone modes before taking ownership.
- **A refused host start can leave an empty identity directory and lock.** Merged-document, policy and device refusals now follow identity custody, so an unsafe identity can be reported first; preserving the earlier order would require separating validation from guarded registration/runtime preparation.
- **Use `capyctl preflight` to inspect state without preparing it.** Run
  `capyctl preflight --state-dir <directory> --role standalone` or use
  `--role server`. It reports whether the inspected startup checks accept
  the configuration and state, whether migrations would be needed, whether
  paths are safe, and whether the kernel shows an owner. Text is the default;
  use `--json` for a machine-readable report. It changes no state contents,
  directory entries or permissions, creates nothing, and takes no ownership.
  A read of a file owned by another user can update its access time; the
  report names that exception. It does not run engines or contact hosts.
  Its exit statuses are:
  - **0 — accepted:** the inspected checks predict no startup refusal at that instant.
  - **2 — refused:** a configuration or path rule refuses startup, or a server controller-state fault uses its existing configuration-error class.
  - **5 — refused:** the store is newer than this binary supports or has incompatible pre-release lineage.
  - **6 — retry:** an owner is positively identified, or the evidence changed during inspection.
  - **13 — refused or failed:** startup would fail on the store, or preflight itself hit an unexpected I/O or internal failure.
  - **28 — unavailable:** `preflight_unavailable`; the answer cannot be determined here.
  A container's restricted kernel view, an unsupported filesystem or store
  recovery that needs a writable open produces 28, not permission to proceed.
  An initialized **server** currently returns 28 even after a normal stop
  because its write-ahead log remains nonempty
  ([#373](https://github.com/edurdias/capyctl/issues/373)).
  A normally stopped standalone closes its store and can give a definite
  answer in a supported environment. Do not delete or truncate a database
  log to force an answer. Leave registrations alone on 28 and read the
  normal startup result instead. Preflight is only a snapshot: keep
  preparation and startup serialized with the supervisor's outer lock.
  Never externally hold `controller.lock` to hand it to startup. See
  [preflight guidance](../operations/install.md#non-writing-state-preflight-for-a-supervisor).
- **llama.cpp card/system-memory splits still need a custom engine.**
  A new built-in deployment that asks for GPU-layer or weight/cache placement
  without a declared memory budget is refused before checkpoint work.
  Declare a budget large enough to hold the whole model on the card, or use
  a custom engine with measured GPU and RAM resources for a real split.
  With a declared budget on a discrete card, the whole-model sizing refusal
  still comes after the first checkpoint measurement. It can report
  `llamacpp_split_memory_unsupported`; this is better timing and guidance,
  not real split support. [#337](https://github.com/edurdias/capyctl/issues/337)
  remains open.
- **The embeddings limits from 0.2.0 remain.** No embeddings model has passed
  all its live checks. The chat-style memory budget for small models on
  unified memory ([#349](https://github.com/edurdias/capyctl/issues/349)),
  engine-specific errors for oversized input
  ([#350](https://github.com/edurdias/capyctl/issues/350)), and the observed
  llama.cpp BERT tokenizer differences for Korean and Hindi
  ([#351](https://github.com/edurdias/capyctl/issues/351)) remain open.
- **The first SGLang launch after a machine reboot still needs a real-machine check.**
  [#302](https://github.com/edurdias/capyctl/issues/302)'s fix is tested, but
  not yet confirmed on a real machine. A deployment's stored GPU-inventory
  fingerprint includes the kernel's boot identity, so before 0.2.0 the first
  launch after a reboot presented a stale fingerprint and was refused.
  CapyCTL 0.2.0 and later use the current start's fingerprint instead of the
  old deployment's copy. A standalone role still refuses a changed host name
  with `host_name_changed`: keep a container's host name stable when reusing
  its state. If a first launch after a restart fails on 0.2.x, the refusal
  names which placement check failed; please report it on the issue.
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
- **Other 0.2.0 limits still apply.** Cold kernel builds can exceed a start
  window and need another start after cleanup; cache reuse is conditional.
  Checkpoint file counting is not automatically narrowed. Recipe certification
  on real hardware continues. See the
  [0.2.0 remarks and known limits](../operations/release-notes-0.2.0.md#remarks-for-people-trying-this-release).
  CPU and Fake-engine tests are not qualification.
- **What to report:** the command and output, `capyctl --version`, the role,
  and the relevant configuration or status with secrets removed. For preflight,
  include the JSON report, filesystem type, whether it ran in a container,
  and whether the role had stopped normally. For an engine failure, include
  its name and version.

## Fixes

- **llama.cpp placement sizing reports the right remedies.** Without a declared memory budget, numeric GPU-layer counts and weight/cache placement options are refused before checkpoint work (exit 2). With a budget on a discrete card, a whole-model bound failure is reported after first measurement: raise the GPU budget so it holds the whole model, or use a custom engine with measured GPU and RAM resources for a real split. Stored capacity diagnostics retain exit 4 at start. Budgeted configurations keep their existing accounting and sizing rules, and stored deployments remain readable.
- **Invalid role settings stop with exit 2.** Server, host and standalone reject
  invalid settings as `invalid_config`, with the field, rejected value and
  allowed range or rule, consistently for YAML, `--set` and environment overrides.
  The shipped services do not restart on this configuration error. Real internal
  failures still use exit 13.
  `capyctl validate config` now uses `invalid_value` for an out-of-range value;
  conflicting settings retain `unsupported_combination`.
- **Hosts validate before connecting.** Whenever a `resource_policy` block
  exists, host startup now validates the whole published document, including
  resource ranges, engine profiles, fingerprints, model-store settings, labels
  and memory-domain shape. Failures report `invalid_config` and exit 2; the
  shipped host service stays down until the document is fixed and the service
  is started again. Previously, on every host type (discrete, unified or
  GPU-less), these failures reached the server, which already refused them;
  the host stayed up, logged the refusal and kept reconnecting. A host without
  a `resource_policy` block keeps its previous startup behavior.
  Engines left running before a bad edit are not killed by this startup
  refusal: the shipped host units use `KillMode=process`, so those engines
  remain unattended until the host starts again
  ([service process handling](../operations/install.md#why-killmodeprocess)).
- **A losing second role start no longer changes prepared state.** I stop the old role before upgrading every possible contender; older binaries retain their old pre-lock writes.

## New features

- **Check state before a supervisor prepares it.** I can run `capyctl preflight`
  without changing contents, entries or permissions or taking ownership, with
  text or JSON verdicts for compatibility, paths and the observed kernel lock.
  I get a separate unavailable status when this environment cannot decide,
  rather than a retry loop; any non-owner read-only access-time exception
  names its path. This is a snapshot, not a reservation or migration-success
  promise. I still serialize preparation and startup with my supervisor's
  outer lock, leave registrations alone on unknown, and never delete/recreate
  or externally hold `controller.lock` to hand ownership to startup.
