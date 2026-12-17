# Status: Rename CapyCTL to Shardio Keystone and retire standalone docs site — 2026-12-17 (branch `feat/keystone-rebrand`)

Per ADR 0054 (`docs/design/adr/0054-rename-keystone.md`), renamed the project
from CapyCTL (`capyctl`) to Shardio Keystone (`keystone`) under
`shardiolabs/keystone` with no backwards-compatibility aliases:

- **Code & packaging.** Renamed all 15 workspace crates (`capyctl-*` to
  `keystone-*`), the protobuf package, the CLI binary, `KEYSTONE_*` environment
  variables, state/config paths, `keystone-{server,host,standalone}.service`
  units, runtime guard module, and embedded web UI.
- **Docs & site.** Retired `site/`, `.github/workflows/site.yml`, and
  `docs/brand/`; technical documentation lives in `README.md` and `docs/`,
  overview lives at `https://labs.shardio.ai/projects/keystone`, and the
  installer URL is `https://labs.shardio.ai/keystone/install.sh`.
- **Name guard.** Extended `scripts/check-name.sh` to forbid `capyctl` outside
  historical records alongside `mllm`.

Verified with `cargo fmt`, `scripts/check-name.sh`, `cargo clippy --workspace --all-targets`,
`cargo test --workspace`, runtime unit tests, web lint/check/test/build,
shellcheck, and installer/change-assembly tests. CPU and Fake-engine tests are
not qualification; live GPU qualification remains required before `0.5.0`.

# Release note: Breaking changes

- **Renamed to Shardio Keystone (`keystone`).** The binary, crates, environment
  variables (`KEYSTONE_*`), config/state directories, systemd units
  (`keystone-*.service`), and release archives now use `keystone` under
  `shardiolabs/keystone` (ADR 0054). There are no backwards-compatibility
  aliases for `capyctl`; `0.5.0` starts fresh. Technical documentation now lives
  directly in the repository (`docs/`), with the overview at
  `https://labs.shardio.ai/projects/keystone` and the installer at
  `https://labs.shardio.ai/keystone/install.sh`.
