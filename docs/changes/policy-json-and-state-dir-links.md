# Status: Document compact engine policy JSON and cross-link safe state-directory rules — 2026-12-05 (branch `docs/policy-json-and-state-dir-links`)

Resolved documentation issues #364 and #365:

- Documented in [Engine options](../guide/engine-flags.md#saving-and-comparing-the-json-table) that `capyctl engine flags <family> [--version V] --format json` reads only the compiled policy tables without state, runtime or network access, emits deterministic output for fixed inputs, and uses its redirected/piped one-line compact form (not RFC 8785) as the supported saved-table form for byte comparison, with `jq -cS .` noted for key-only normalization without sorting arrays.
- Clarified the ancestor safety rule in [Layout](../operations/install.md#layout) (group-write refuses, the sticky bit is not an exemption, and a private `0700` child under `/tmp` or `/var/tmp` does not cure its writable ancestor) and cross-linked it from [Files and state](../operations/configuration.md#files-and-state), [Standalone](../operations/install.md#standalone) and [Run on one machine](../guide/one-machine.md#2-start).

Documentation-only change; no runtime behavior, permissions policy or tests changed.

# Release note: Documentation

- **Engine policy JSON and safe state directories.** [Engine options](../guide/engine-flags.md#saving-and-comparing-the-json-table) now documents the redirected compact JSON form of `capyctl engine flags --format json` as the supported saved-table form for byte comparison, and [Files and state](../operations/configuration.md#files-and-state) and [Run on one machine](../guide/one-machine.md#2-start) cross-link the safe state-directory ancestor rule in [Layout](../operations/install.md#layout).
