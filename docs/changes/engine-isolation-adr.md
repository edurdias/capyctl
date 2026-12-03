# Status: Required engine isolation proposed — 2026-12-03 (branch `docs/adr-engine-isolation`)

I propose [ADR 0051](../design/adr/0051-engine-isolation.md) for owner approval. The owner's next-minor scope is filesystem and network confinement together, opt-in and off by default, with named refusals and no silent downgrade. I propose private deployment caches, a common Landlock launcher, complete manager/namespace network backends, honest effective status and refusal of incompatible groups/helpers/exporters. Landlock TCP plus socket-family seccomp alone does not establish a loopback-only boundary. No runtime, configuration, protocol or installed-service behavior changes in this documentation pull request. CPU and Fake-engine tests are not qualification; per-engine discrete/unified-memory qualification and negative access tests remain required before any compatibility or performance claim.

# Release note: none
