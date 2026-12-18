# Shardio Keystone 0.5.0

Shardio Keystone 0.5.0 is the first release under the **Shardio Keystone** name
(`keystone`) and the `shardiolabs` GitHub organization (formerly CapyCTL,
ADR 0054). For step-by-step upgrade instructions from `0.4.0`, see the
[0.5.0 migration guide](migration-0.5.0.md).

## Remarks for people upgrading to 0.5.0

- **Clean rename, no compatibility aliases.** The binary (`keystone`), crates
  (`keystone-*`), protobuf package, environment variables (`KEYSTONE_*`),
  configuration and state directories (`~/.config/keystone`,
  `~/.local/state/keystone`, `/etc/keystone`, `/var/lib/keystone`), systemd
  units (`keystone-{host,server,standalone}.service`), and release archives
  (`keystone-0.5.0-linux-{x86_64,aarch64}.tar.gz`) all use `keystone`. State
  written by CapyCTL `<= 0.4.0` cannot be reopened by `0.5.0`, and CapyCTL and
  Keystone roles cannot talk to each other: `0.5.0` starts fresh.
- **Store schema unchanged from 0.4.0.** No new store migrations were added in
  `0.5.0` (stamp remains 72); the incompatibility with `0.4.0` is purely the
  product-name rename in persisted markers, digests, and wire namespaces.
- **Legacy CapyCTL installer pinned to `0.4.0`.** Existing links to
  `edurdias.github.io/capyctl/install.sh` remain pinned to the final CapyCTL
  `0.4.0` release with a deprecation warning. New Keystone installs use
  `https://labs.shardio.ai/keystone/install.sh` (or `install.sh` from this
  release).
- **Documentation moved into the repository.** Technical guides and references
  live directly in [`docs/`](../README.md) on GitHub; the project overview
  lives at `https://labs.shardio.ai/projects/keystone`.
- **Verification scope.** `0.5.0` is a rename and packaging release over the
  `0.4.0` runtime with no inference-engine or scheduler logic changes. Verified
  by hosted CPU checks, web checks, runtime unit tests, installer tests, and
  reproducible dual-architecture release packaging. CPU and Fake-engine tests
  are not native GPU qualification; report any rename regressions on GitHub
  Issues.

## Breaking changes

- **Renamed to Shardio Keystone (`keystone`).** The binary, crates, environment
  variables (`KEYSTONE_*`), config/state directories, systemd units
  (`keystone-*.service`), and release archives now use `keystone` under
  `shardiolabs/keystone` ([ADR 0054](../design/adr/0054-rename-keystone.md)).
  There are no backwards-compatibility aliases for `capyctl`; `0.5.0` starts
  fresh. Technical documentation now lives directly in the repository
  ([`docs/`](../README.md)), with the overview at
  `https://labs.shardio.ai/projects/keystone` and the installer at
  `https://labs.shardio.ai/keystone/install.sh`.
