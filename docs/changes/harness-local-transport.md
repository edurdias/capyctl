# Status: Bounded local transport for the live-row harness — 2026-12-01 (branch `stack/20-harness-local-transport`)

The live-row harness can run rows on the local machine through a bounded local
transport, including command execution and file copies. This is test tooling
only; it does not change controller or engine behavior. CPU and Fake-engine tests
are not qualification. Native engine rows still require their separate live
qualification gates on the selected machine.

# Release note: none
