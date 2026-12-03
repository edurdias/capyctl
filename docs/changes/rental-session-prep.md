# Status: One rented GPU session prepared — 2026-12-03 (branch `live/rental-session-0.2`)

I prepare one Shadeform rental session under the owner's 2026-12-03 authorization
and $20 cap, supervised by `shade_session.py` with independent provider auto-delete.
The retained-state reboot comparison starts on published 0.1.12, then A's upgrade
and B use the same checksum-verified local 0.2.1 draft assets through the actual
installer's `file://` path. The network-isolated engine observations follow;
adopted restart-parked wake and the ADR 0044 standard installer remain optional.
I recommend the available Scaleway H100 Ubuntu 24.04/CUDA 13 image at $3.30/hour
($13.20 for four hours), with its documented guest-reboot storage preservation.
The runner checks glibc 2.39 before remote mutation: the cheaper Ubuntu 22.04
images cannot run these release binaries. Host-name continuity stays a live guard.

I add offline tests for stage ordering, fake-state reboot resume, disk/state/host
continuity, cleanup-manifest containment and ambiguous-command non-repetition,
plus stage fixtures. The initial state tests failed while their helper was absent;
the integrated 45 tests now pass, as do Bash syntax, pinned ShellCheck 0.11.0,
Python byte-compilation and the no-connection dry run against the real local
draft assets. New regressions cover asset tampering/missing assets, glibc rejection,
process-group shutdown, resume mismatch preservation, and cleanup before supervised
deletion on success, failure and deadline. Create/restart request previews used
the CLI's no-network dry-run mode only. No instance was created, restarted or
deleted, and no rented machine or GPU was used.
CPU and Fake-engine tests are not qualification. The actual reboot, first-start,
offline engine, preflight and installer results remain live checks. A complete
strict installer run needs a valid full artifact lock; the prepared sandbox
probe does not qualify that missing row.

# Release note: none
