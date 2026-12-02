# Status: Stabilize the fixed-share management test — 2026-12-02 (branch `fix/flaky-fixed-share-lock-test`)

The T52 fixed-share management test (SPEC §8.2) failed intermittently for two independent reasons, both in the test. Production code is unchanged.

First, its observation callback asserted with an immediate `try_lock()` that the observation I/O holds no store lock. The background coordinator can own that mutex independently at that instant, so the assertion failed although the caller had released it. The callback now waits up to five seconds for another thread to acquire the mutex while the callback is still blocked; a caller retaining the lock across observation I/O still fails.

Second, embedded acceptance also compares the role's physical RAM with its cgroup memory ceiling (`fixed_share_total_exceeds_ceiling`, SPEC §8.2), and the test used the real host reader. Inside any memory limit below the machine's RAM, such as CI's 16 GB limit, acceptance refused every request with that code, so the test's `fixed_share_capacity_unobserved` assertion failed (reproduced deterministically with `systemd-run --user --scope -p MemoryMax=16G`). The test now injects a memory reading whose physical total equals its ceiling, so it proves the observation rules wherever it runs. The refusal itself stays covered by `tighter_cgroup_refuses_submission_without_deployment_or_operation`. The assertion message now prints the refusal body.

The test lives in the `configuration` integration target, not the library target. CPU and Fake-engine tests are not qualification. No live check is needed for this test-only correction.

# Release note: none
