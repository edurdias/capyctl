# Status: Set up a coding agent with its own inference key — 2026-12-04 (branch `feat/harness-setup`)

Under [ADR 0052](../design/adr/0052-harness-setup.md), the CLI can configure Pi and omp for a running role without starting either agent or any model. Each registration gets its own named inference key, or uses the key delivered by the role owner. The provider file contains a reference, not the secret. Set-up refuses conflicting edits unless the user requests a private backup and replacement. Status reads local files; refresh and removal are explicit. [Configure a coding agent](../guide/harnesses.md) covers these commands and their inverse.

T73–T75 exercise both file formats in temporary homes, including discovery, forced replacement, private delivery, rollback and an older role. The first real-engine checks failed. On a standalone Fake role, both installed agents sent the unsupported `store` field and received HTTP 400. The provider now tells them to omit that field. CPU and Fake-engine tests are not qualification: both agents still need a successful real-engine prompt followed by removal and an independent revocation check. OpenCode is not implemented.

# Release note: CLI

- **Configure Pi or omp.** `capyctl pi` and `capyctl omp` write a provider for the role's visible chat routes. Each agent has a separate key; neither command prints it. Preview with `--dry-run`, inspect with `--status`, update with `--refresh`, or undo with `--remove`.
