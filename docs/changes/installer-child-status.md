# Status: Preserve installer child exit statuses — 2026-12-04 (branch `fix/install-batch`)

A live installation stopped with “No child processes” after pip printed its success message. The host had no recorded exit status for the command but marked the job failed and released its reservation. I registered installer commands with the role's orphan reaper at spawn, so only the installer waits for them (SPEC §13.2; ADR 0044 §4). A missing wait result is not a successful exit. Without an observed status, the worker reports an unknown outcome, retains the reservation and leaves the files for reconciliation.

In an isolated process group, the unregistered child's owner got `ECHILD` after an orphan sweep. With registration, the same command returned its actual exit code of 1. The T57 tests sweep for orphans and repeatedly inspect and reconcile an installation during a multi-step build. They also cover a missing wait with and without a previously observed exit status. CPU and Fake-engine tests are not qualification; the native installation still needs a live rerun.

# Release note: Fixes

- A host that reaps orphaned processes no longer interrupts an engine installation by taking a build command's exit status. If the installer cannot establish how a command ended, it keeps the reservation rather than treating the work as a clean failure.
