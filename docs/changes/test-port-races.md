# Status: Distinct ports in native execution test fixtures — 2026-12-01 (branch `stack/00-test-races`)

Native execution test fixtures use the shared test port allocator for their
engine and LMCache grant ports. Ports no longer repeat when the kernel recycles
a released ephemeral port, which could make a valid fixture fail admission as
`unauthorized`. A regression test checks distinct, bindable ports outside the
kernel's ephemeral pool; it fails with the previous helper. This is test tooling
only. CPU and Fake-engine tests are not qualification; native engine
qualification remains separate.

# Release note: none
