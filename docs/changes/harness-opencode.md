# Status: Set up OpenCode as a coding agent — 2026-12-08 (branch `feat/harness-opencode`)

Under [ADR 0052](../design/adr/0052-harness-setup.md), the CLI now supports `capyctl opencode` alongside `capyctl pi` and `capyctl omp`. It writes `provider.capyctl` (using `@ai-sdk/openai-compatible`, `options.baseURL`, a `{file:...}` reference to the private 0600 named-key file, and discovered chat routes with optional `limit.context` / `limit.output`) and optional top-level `model` in `opencode.json` under `OPENCODE_CONFIG_DIR` or `$XDG_CONFIG_HOME/opencode`. It refuses `opencode.jsonc` so comments are never stripped, preserves user edits, saves private 0600 backups on `--force`, and restores the original file on `--remove`. `scripts/live/harness/check.py` now also supports `opencode`.

T73–T75 integration tests and unit tests for `scripts/live/harness/check.py` cover configure, refresh, conflicts, `--force`, single-file `--make-default` undo, `opencode.jsonc` refusal, and `OPENCODE_CONFIG_DIR`. OpenCode 1.18.33 was exercised locally against an isolated loopback server to confirm `{file:...}` secret resolution, `options.headers`, and `--format json` output; CPU and Fake-engine tests are not native engine qualification, and a live real-engine check via `scripts/live/harness/check.py opencode` is still required before claiming qualification.

# Release note: CLI

- **Configure OpenCode.** `capyctl opencode` writes a `capyctl` provider in `opencode.json` with a separate named inference key referenced via `{file:...}` (never written inline). Preview with `--dry-run`, inspect with `--status`, update with `--refresh`, or undo with `--remove`.
