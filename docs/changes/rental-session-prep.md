# Status: One rented GPU session prepared — 2026-12-03 (branch `live/rental-session-0.2`)

I prepare a provider-neutral, one-GPU rental plan and resumable workstation driver
for issue 302's real-reboot comparison on published 0.1.12 and 0.2.0, selected
published 0.2.x release checks, and issue 371's network-isolated SGLang/vLLM
starts. The optional adopted restart-parked wake uses a separate environment;
the optional ADR 0044 installer check stays last and separate from release state.
The new AGENTS.md authorization is to be confirmed by the owner before the
session, following ADR 0035 §14's session-local installs, fingerprints and cleanup.

I add offline tests for stage ordering, fake-state reboot resume, disk/state/host
continuity, cleanup-manifest containment and ambiguous-command non-repetition,
plus stage fixtures. The initial state tests failed while their helper was absent;
the integrated 24 tests now pass, as do Bash syntax, pinned ShellCheck 0.11.0,
Python byte-compilation and the no-connection dry run. No rented machine or GPU
has been used by this preparation.
CPU and Fake-engine tests are not qualification. The actual reboot, first-start,
offline engine, preflight and installer results remain live checks. A complete
strict installer run needs a valid full artifact lock; the prepared sandbox
probe does not qualify that missing row.

# Release note: none
