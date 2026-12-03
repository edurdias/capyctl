# Status: Non-writing state preflight — 2026-12-02 (branch `feat/state-preflight`)

I added `capyctl preflight --state-dir ROOT --role standalone|server`, with
text by default and JSON on request (ADR 0021; SPEC §§14, 15.3; issue #360).
I report the binary's store range, migration stamp, released-v59 lineage,
compatibility and pending migrations, startup path rules, registration
presence/would-copy decisions and kernel controller-lock observations. Normal
refusals still produce the report, with `schema_version: 1` and an overall
accepted, refused, retry, unavailable or failed verdict. An internal preflight
failure is `failed`, not a predicted startup refusal. I reserve exit 6 for a
positively held owner or changing evidence; exit 28 emits the top-level
`preflight_unavailable` code when the environment or unrecovered store prevents
a decision here, while checks retain its specific cause.
I apply startup's configuration selection and override precedence, including
`CAPYCTL_CONFIG` and `--set`, using the same pure setting checks.
Missing implicit defaults are validated in memory, not generated.
I describe the existing standalone permission repairs without doing them;
server remains strict, and a prepared writable outer root stays refused.

I inspect a closed store's main image with `immutable=1` through a
write-rejecting VFS. Missing or empty WAL permits a definite compatibility
decision; I compare database, sidecar, directory-custody and ownership
observations before and after reading. Nonempty WAL/journals, held ownership
or changing observations remain unknown, with recovery-required and retry
results kept distinct. The answer is for that instant, not a reservation.
An initialized server currently leaves a nonempty WAL after a normal stop,
so its preflight reports 28. I keep `--role server` for its path and
configuration checks and read acceptance from the normal server start,
without replacing registrations first. A normal standalone stop closes its
store and removes or empties its WAL.
I neither take controller ownership nor create, repair, chmod, migrate,
copy registrations, initialize sessions, refresh runtime helpers, probe engines
or contact hosts. The existing newer-store and prerelease-lineage messages
remain distinct under `store_from_newer_version` (SPEC §13.2, T33). Invalid
SQLite predicts a store failure, not a temporary inspection limitation.

I request no-atime reads. A readable file owned by another user can fall back
to ordinary read-only access with an explicit per-path access-time exception;
contents and all other metadata remain protected. Unsupported filesystems,
restricted kernel visibility and unavailable no-follow boundaries stay
unavailable. The operations guide says when exit 0 is unreachable and how I
use normal startup's result without replacing registrations first.

I added T01/T03/T04/T33/T37 regression coverage for whole-tree and parent
snapshots, access metadata, names, modes, sizes, hashes and sidecars across
missing, empty, older/current/newer, lineage, unsafe-path, held-lock, live WAL,
hot-journal and planned-permission cases, plus a read-only mount check when
private mounts are permitted. CPU and Fake-engine tests are not engine or
hardware qualification.
The local fast gate provisions protected scratch and runs the preflight
integration target explicitly. Missing supported scratch fails unless an
explicit test-only opt-out is set; capability-specific probes remain optional.
I still need the release's live engine and hardware checks; this offline
inspection changes neither their status nor their qualification requirements.

I build on issue #361's early controller ownership and reuse the actual
startup decisions for path access, creation and permission repair. I keep
startup's error priority, missing-ancestor checks, setting-validation order
and repair boundary unchanged; preflight does not introduce permissive
parallel validators. Existing server directories remain strict on first
start as well as later starts. Neither change adds a protocol, migration,
lock path or format, or durable-session format (ADR 0017 §2). Compatibility
inspection remains the same pure decision used by normal migration startup.
I share startup's missing-directory plan and ask the kernel whether its
nearest existing parent permits creation, without trying mkdir. Startup
still obtains its creation result from the actual mkdir; I add no new kernel
inspection requirement to normal startup.

# Release note: New features

- **Check state before a supervisor prepares it.** I can run `capyctl preflight`
  without changing contents, entries or permissions or taking ownership, with
  text or JSON verdicts for compatibility, paths and the observed kernel lock.
  I get a separate unavailable status when this environment cannot decide,
  rather than a retry loop; any non-owner read-only access-time exception
  names its path. This is a snapshot, not a reservation or migration-success
  promise. I still serialize preparation and startup with my supervisor's
  outer lock, leave registrations alone on unknown, and never delete/recreate
  or externally hold `controller.lock` to hand ownership to startup.
