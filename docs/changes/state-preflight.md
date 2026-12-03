# Status: Non-writing state preflight — 2026-12-02 (branch `feat/state-preflight`)

I added `capyctl preflight --state-dir ROOT --role standalone|server`, with
text by default and JSON on request (ADR 0021; SPEC §§14, 15.3; issue #360).
I report the binary's store range, migration stamp, released-v59 lineage,
compatibility and pending migrations, startup path rules, registration
presence/would-copy decisions and kernel controller-lock observations. Normal
refusals still produce the complete report, with exit precedence 13, 5, 2, 6.
I apply startup's configuration selection and override precedence, including
`CAPYCTL_CONFIG` and `--set`, and share its pure runtime-setting checks.
Missing implicit defaults are validated in memory, not generated.
I describe the existing standalone permission repairs without doing them;
server remains strict, and a prepared writable outer root stays refused.

I inspect a closed store's main image with `immutable=1` through a no-atime,
write-rejecting VFS. Missing or empty WAL permits a definite compatibility
decision; I compare database, sidecar and ownership observations before and
after reading. Nonempty WAL/journals, held ownership or changing observations
remain unknown. The answer is for that instant, not a reservation.
I neither take controller ownership nor create, repair, chmod, migrate,
copy registrations, initialize sessions, refresh runtime helpers, probe engines
or contact hosts. The existing newer-store and prerelease-lineage messages
remain distinct under `store_from_newer_version` (SPEC §13.2, T33).
I reject network, stacked and unrecognized filesystems before data reads when
their atime behavior cannot be guaranteed by a local `O_NOATIME` descriptor;
the report names `inspection_noatime_unavailable` rather than weakening the
literal metadata guarantee.

I added T01/T03/T04/T33/T37 regression coverage for whole-tree and parent
snapshots, access metadata, names, modes, sizes, hashes and sidecars across
missing, empty, older/current/newer, lineage, unsafe-path, held-lock, live WAL,
hot-journal and planned-permission cases, plus a read-only mount check when
private mounts are permitted. CPU and Fake-engine tests are not engine or
hardware qualification.
I still need the release's live engine and hardware checks; this offline
inspection changes neither their status nor their qualification requirements.

I kept this independent of issue #361's earlier-startup-lock change: neither
requires the other, and neither changes a protocol, schema stamp, lock path or
format, or durable session format (ADR 0017 §2). If both touch ownership
composition, I retain the shared pure metadata/startup-permission validators
and unchanged messages alongside #361's staged guard and lock-access refusals.
Standalone's existing repair scope and the server's strict rules remain
distinct. Compatibility inspection remains the same pure decision used by
normal migration startup.

# Release note: Fixes

- **Check state before a supervisor prepares it.** I can run `capyctl preflight`
  without changing state or taking ownership, with text or JSON decisions about
  compatibility, paths and the observed kernel lock. Nonempty WAL, changing
  files, held ownership or restricted visibility can be inconclusive. This is
  a snapshot, not a reservation, migration-success promise or authorization to
  start models; startup still rechecks. I still serialize preparation and
  startup with the supervisor's own outer lock and never delete/recreate or
  externally hold `controller.lock` to hand ownership to startup.
