# Status: The five 0.2.2 fixes are already released — 2026-12-04 (branch `docs/release-notes-0.2.2-to-main`)

The five fixes that `main` carried as change files, issue 370 (private creation does not depend on the umask), issue 373 (a graceful server stop closes its state), the TensorRT-LLM wording, issue 382 (the installer checks the C library) and issue 384 (a GPU reading that never came keeps the role's memory shape), shipped in 0.2.2 from `release/0.2` (tag `v0.2.2`). Their status entries are already in this runbook below, taken from the release branch, and the 0.2.2 notes are [release-notes-0.2.2.md](../operations/release-notes-0.2.2.md). I removed their five change files from `main`, so assembling the next minor does not present them as new or repeat their runbook entries; this file is the one note that carries them forward, as already shipped. This follows the patch-release handling in `docs/operations/releasing.md` and its draft update in pull request 385.

This is documentation only: no code, version, tag or release changes. CPU and Fake-engine tests are not qualification.

# Release note: Fixes

- **Already shipped in 0.2.2.** These fixes were released in [0.2.2](../operations/release-notes-0.2.2.md) and are not new in this release: new private state and model-source files are created with explicit permissions whatever the shell's umask; a graceful server stop closes its state cleanly; the installer checks the binary's C library requirements before placing files; a role started before the GPU answers no longer treats a discrete machine as unified memory; and the TensorRT-LLM messages say it is not supported. If you upgrade from 0.2.2, nothing in this list changes for you.
