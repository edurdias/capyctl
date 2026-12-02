# Status: Stabilize the fixed-share observation lock test — 2026-12-02 (branch `fix/flaky-fixed-share-lock-test`)

The T52 fixed-share management test (SPEC §8.2) no longer mistakes the background coordinator's independent store work for a lock held by the observation caller. Its observation callback waits up to five seconds for another thread to acquire the store mutex before returning. A caller retaining that mutex across observation I/O still fails the assertion. Production code is unchanged; neighbouring management tests contain no equivalent immediate lock assertion to update.

The reported failure did not recur in 30 original-test runs pinned to CPU 0 (30 passed, 0 failed). With the revised assertion, the same integration test passed all 50 CPU-0-pinned runs. The test lives in the `configuration` integration target, not the library target.

CPU and Fake-engine tests are not qualification. No live check is needed for this test-only correction; existing native fixed-share qualification requirements are unchanged.

# Release note: none
