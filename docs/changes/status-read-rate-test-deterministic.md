# Status: Status read rate test no longer depends on wall-clock time — 2026-12-06 (branch `fix/status-read-rate-test-deterministic`)

For issue #416 (T61, ADR 0046 security follow-up L5). The management
integration test `grant_status_read_rate_is_per_grant_and_does_not_throttle_admin`
sent eight status reads for one grant and required the ninth to be refused,
which holds only when all nine land inside one real second. In the full
workspace suite on a loaded machine the ninth read was answered, and
`scripts/ci-local.sh --deep` failed on unrelated changes (three of four runs
on 2026-12-06). The test now reads until the grant is refused, requires at
least eight accepted reads first, and checks the same 429 `queue_full`
retryable refusal; other grants and the admin credential are still checked
to keep their own capacity. The limiter's exact window stays covered by its
unit tests on a supplied clock. No product code changed.

CPU and Fake-engine tests are not qualification; this change needs no live
check.

# Release note: none
