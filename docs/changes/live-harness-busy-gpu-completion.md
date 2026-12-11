# Status: Live harness completes a busy-GPU refusal and keeps the marker through collection — 2026-12-10 (branch `fix/live-harness-busy-gpu-completion`)

Fixes issue #463 in the 0.2.0 live harness (`scripts/live/v020`). `remote.sh
all` took the session marker and then checked for GPU compute processes; a
refusal there, or a failed `nvidia-smi` query, exited before the exit trap was
installed, so no `completion.json` was written, `run.sh` waited until its
session deadline and the marker stayed until `--purge-only`.

- `remote.sh all` now installs its exit trap before the GPU check. A refusal
  writes `refusal.json` (reason and the PIDs found) and the normal finish path
  runs: cleanup, summary, a `completion.json` with a nonzero exit code and
  `verdict: refused`, and collection. `gpu-before.json` is written only for an
  idle GPU, so cleanup after a refusal does not fail on the processes that
  caused it. `run.sh` stops at the next poll and prints the refusal reason.
- Ownership is kept through collection. Neither the remote finish path nor
  `session.py down` removes the marker any more; `run.sh` releases it only
  after collecting, by purge (marker removed after the session root) or, with
  `--keep`, by the new `remote.sh release`. Release removes the marker only
  when it names this session. A second session therefore cannot start and
  archive a completion record before the first runner has collected it, which
  is why the fix withdrawn from #461 (release at refusal) was unsound. If
  collection fails, the marker stays until `run.sh --local --purge-only` (or
  the same target with `--purge-only`), as before.
- `session.py begin` also archives a previous attempt's `refusal.json`.

Tests: the new `scripts/live/v020/test_refusal_completion.py` (busy GPU and
failed query each write a refused completion record, export it and keep the
marker; release ends ownership only for this session; `down` alone keeps the
marker; `begin` archives a refusal) fails before the change (3 failures,
3 errors) and passes after; all 184 tests under `scripts/live/v020` pass with
a fake `nvidia-smi`, without a GPU. CPU and Fake-engine tests are not
qualification; the harness change still needs a live session on a host with a
busy GPU to confirm the refusal path end to end.

# Release note: none
