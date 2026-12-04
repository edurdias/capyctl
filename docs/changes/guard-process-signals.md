# Status: Test role process ownership — 2026-12-04 (branch `test/guard-process-signals`)

I changed the CLI test guard to check its child handle before sending a signal. It signals a group only while its own running child still leads that group. Dropping a guard after the child was reaped used to signal the old group number. The T02/T37 regression keeps a second child in that group and checks it can exit normally after the guard drops. This changes only the test harness; no live engine check applies. CPU and Fake-engine tests are not qualification.

# Release note: none
