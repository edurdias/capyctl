# Status: LMCache shared-memory cleanup — 2026-12-01 (branch `fix/lmcache-058-shm-cleanup`)

ADR 0034's 0.5.8 audit amendment and the data-retention policy now record
ownership-bounded cleanup for CPU KV segments and FD-channel sockets. Tagged
sources show that LMCache 0.5.6, 0.5.7 and 0.5.8 all use
`lmcache_kv_<pid>_<counter>` for CPU KV IPC; this is not a new 0.5.8 name.
Cleanup requires the launch UID and a recorded, verified-gone process-group
member for a segment. An FD socket requires the exact allocated LMCache
request port, the launch UID and no alive owning process. A matching name
alone is never sufficient; peer resources and ambiguous artifacts stay intact.

The source audit also documents 0.5.8's mode-0666, unauthenticated,
deliver-only `SCM_RIGHTS` channel: export IDs select pending FDs, a known ID
permits replacement, and connections and pending deliveries expose local
resource-denial surfaces. It does not establish cached-KV read access through
that channel. With untrusted local users, disable LMCache-driven mode or,
preferably, LMCache entirely. No LMCache runtime hardening is added.

CPU and Fake-engine tests are not qualification. Native-engine checks still
owe normal-stop, restart and forced-stop artifact cleanup evidence, including
preservation of another instance's resources; the audit adds no qualified row.
The live harness identifies stack step 17 as a dependency of those cleanup arms;
the dependency does not relax their native evidence or ownership requirements.

# Release note: Fixes

- **LMCache cleanup after stop.** Removes proven-owned CPU shared-memory
  segments and stale FD-channel sockets without deleting another instance's
  resources. Documents the FD channel's local-user risks and when to disable
  LMCache.
