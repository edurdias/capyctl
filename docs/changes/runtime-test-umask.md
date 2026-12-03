# Status: a runtime test no longer depends on the process umask — 2026-12-03 (branch `fix/runtime-test-umask`)

`runtime/tests/test_loopback_rendezvous.py`
`test_a_host_named_directory_is_refused_unless_fresh_and_private` (T21) made
its group-readable fixture directory with `os.mkdir(path, 0o755)`. The process
umask narrows that mode: under a umask of 077 the directory came out 0700,
which is private, so the refusal the test expects did not happen and the local
gate's runtime step failed in a shell with that umask. The fixture now sets the
mode with `chmod` after creating the directory. The code under test is
unchanged.

Checked by running that test file under umask 077 (failed before, passes
after) and under 022. CPU and Fake-engine tests are not qualification; no live
check is needed for a test fixture.

# Release note: none
