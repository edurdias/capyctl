# Status: Accepted files-level engine isolation — 2026-12-04 (branch `docs/adr-engine-isolation`)

The owner accepted [ADR 0051](../design/adr/0051-engine-isolation.md) for 0.3.0 on 2026-12-04 and moved it to 0.4.0 later that day. It covers the **files level only**: Landlock filesystem confinement, opt-in and off by default, with required semantics (a start that cannot be confined is refused with a named reason, never a silent fallback). The kernel cache stays shared even with isolation on, the owner's choice of speed over that protection; the accepted risk is stated in the record. Network isolation, the system-manager backend, the private Unix control transport, the host floor setting and the performance claim gate are removed from the record and listed as later. The record keeps the launcher shim, descriptor discipline, the path allowlist and the residual limits. Nothing here is implemented; no runtime, configuration or protocol behavior changes.

CPU and Fake-engine tests are not qualification. Per-engine discrete and unified-memory qualification and negative access tests from inside the confined process remain required before any claim. This design change has no failing-before/passing-after runtime claim, and the site does not publish ADRs.

# Release note: none
