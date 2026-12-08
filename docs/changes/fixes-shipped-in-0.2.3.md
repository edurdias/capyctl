# Status: The 0.2.3 llama.cpp CPU offload fix is already released — 2026-12-08 (branch `docs/release-notes-0.2.3-to-main`)

The fix that `main` carried in `docs/changes/llamacpp-cpu-offload-gpu-bound.md` (issue 337, bounding explicitly budgeted discrete-GPU llama.cpp deployments with CPU weight offload by combined GPU and RAM allocation) shipped in 0.2.3 from `release/0.2` (tag `v0.2.3`). Its status entry is already in this runbook below, taken from the release branch, and the 0.2.3 notes are [release-notes-0.2.3.md](../operations/release-notes-0.2.3.md). I removed its change file from `main` so assembling the next minor does not present it as new or repeat its runbook entry, updated `AGENTS.md` to name 0.2.3 as the latest release, and synced the guide transcripts, upgrade command, release-notes link and installer version example to 0.2.3 (superseding the 0.2.2 example sync in pull request 399); this file carries the fix forward as already shipped, matching the 0.2.2 forward-sync and `docs/operations/releasing.md`.

This is documentation only: no code, version, tag or release changes. CPU and Fake-engine tests are not qualification.

# Release note: Fixes

- **Already shipped in 0.2.3.** This fix was released in [0.2.3](../operations/release-notes-0.2.3.md) and is not new in this release: explicitly budgeted discrete-GPU llama.cpp deployments with stated CPU weight offload now check checkpoint weights against the combined GPU and host-RAM allocation, and `capyctl check` follows the same bound. If you upgrade from 0.2.3, nothing here changes for you.
