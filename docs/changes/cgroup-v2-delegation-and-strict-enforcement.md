# Status: Fix and verify cgroup-v2 delegation and strict confinement enforcement — 2026-12-08 (branch `fix/cgroup-v2-delegation-and-cleanup`)

Running the three ignored engine-installation enforcement tests on a Linux host with delegated cgroup-v2 controls and `bwrap` uncovered and resolved three real-kernel bugs:

1. **Leaf-subgroup delegation discovery (`crates/capyctl-agent/src/engine_install/limits.rs`):** Under Linux cgroup v2's no-internal-process rule, a running process's own cgroup (`/proc/self/cgroup`) cannot enable controllers in `cgroup.subtree_control`. `delegation_available()` and `delegated_parent()` now also check the immediate parent when the process runs in a leaf subgroup (such as systemd `Delegate=yes` + `DelegateSubgroup=...`), while refusing to step out of a `.service` or `.scope` unit into a `.slice`.
2. **Real `cgroupfs` scope removal (`crates/capyctl-agent/src/engine_install/limits.rs`):** Linux `cgroupfs` rejects unprivileged `renameat2(..., RENAME_NOREPLACE)` (`EINVAL`) and `renameat2(..., 0)` (`EPERM`). `OwnedScope::remove_empty()` now checks `fstatfs` for `CGROUP2_SUPER_MAGIC` and removes verified empty cgroups directly through the held parent descriptor with `unlinkat(..., AT_REMOVEDIR)`, keeping the rename-then-recheck path on regular filesystems.
3. **Read-only root in strict `bwrap` confinement (`crates/capyctl-agent/src/engine_install/inputs.rs`):** `confine()` now passes `--remount-ro /` so the sandbox's ephemeral root `tmpfs` is read-only outside `--tmpfs /tmp` and the explicitly writable build subdirectories, and `strict_scope_denies_network_and_outside_writes` places its fixture outside `/tmp` and checks both outside host paths and read-only journal paths.

All three ignored enforcement tests (`delegated_scope_has_enforced_limits_when_available`, `cgroup_oom_stops_only_the_install_worker`, and `strict_scope_denies_network_and_outside_writes`) ran and passed inside a delegated user cgroup-v2 scope (`cpu memory pids`, `cgroup.kill`, and `bwrap`). CPU, Fake-engine, and confinement tests are not native engine qualification; live GPU engine installation remains owed.

# Release note: Engines

- **Fix cgroup-v2 delegated-scope discovery, cleanup, and strict root confinement.** Engine-installation resource scopes now work under systemd `Delegate=yes` + `DelegateSubgroup=...` leaf subgroups, remove empty cgroups cleanly on Linux `cgroupfs`, and remount the strict `bwrap` root filesystem read-only.
