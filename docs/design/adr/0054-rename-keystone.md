# ADR 0054 — The project is Shardio Keystone

**Status:** Accepted (owner decision, 2026-12-17).

## Context

The project was published through `0.4.0` as CapyCTL (`edurdias/capyctl`).
As part of organizing open-source work under Shardio Labs (`shardiolabs`,
`labs.shardio.ai`), the owner renamed the project to **Shardio Keystone**
(`keystone`) for `0.5.0`, transferred the repository to `shardiolabs/keystone`
(preserving GitHub redirects), and moved technical documentation to live solely
in the repository while `labs.shardio.ai/projects/keystone` serves as the
project overview.

## Decision

Everything active is renamed to `keystone` with no backwards-compatibility
aliases for `capyctl`:

| Old | New |
|---|---|
| binary `capyctl`, crates `capyctl-*` | `keystone`, `keystone-*` |
| variables `CAPYCTL_*` | `KEYSTONE_*` |
| `~/.local/state/capyctl`, `~/.config/capyctl`, `~/.local/share/capyctl` | the same with `keystone` |
| `/etc/capyctl`, `/var/lib/capyctl`, user and group `capyctl` | `/etc/keystone`, `/var/lib/keystone`, `keystone` |
| units `capyctl-server\|host\|standalone.service` | `keystone-*.service` |
| archives `capyctl-<version>-linux-<arch>.tar.gz` | `keystone-<version>-linux-<arch>.tar.gz` |
| repository `edurdias/capyctl`, recipes `edurdias/capyctl-recipes` | `shardiolabs/keystone`, `shardiolabs/recipes` |
| installer `edurdias.github.io/capyctl/install.sh` | `labs.shardio.ai/keystone/install.sh` |

Prose says Keystone (or Shardio Keystone); commands, paths and code say
`keystone`. The Astro site (`site/`) and `.github/workflows/site.yml` are
retired; docs live in `README.md` and `docs/`.

## Consequences

Historical plans, specs, ADRs 0001–0053, runbooks, and release notes for
`0.1.0`–`0.4.0` keep `capyctl`. Git history is not rewritten. The legacy
`edurdias.github.io/capyctl/install.sh` remains pinned to `0.4.0` with a
deprecation banner. State written under `capyctl` cannot be reused and roles of
the two names cannot talk to each other: `0.5.0` starts fresh.
`scripts/check-name.sh` keeps both `mllm` and `capyctl` out of everything else.
