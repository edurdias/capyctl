# Status: Release binaries built on Ubuntu 22.04 (glibc 2.35 floor) — 2026-12-08 (branch `ci/release-ubuntu-22-04`)

Owner decision 2026-12-08: build the 0.3.0 Linux x86-64 and ARM64 release archives on an older glibc base (Ubuntu 22.04 / glibc 2.35) so Ubuntu 22.04 and Debian 12 run both architectures dynamically without musl trade-offs.

- Updated `.github/workflows/release-build.yml` to build both architectures on `ubuntu-22.04` and `ubuntu-22.04-arm`, and added a `Check glibc floor` step verifying that `BUILDINFO`'s `glibc_required` and `glibc_warns_below` are both at or below `2.35`.
- Passed `--experimental_allow_proto3_optional` in `crates/capyctl-protocol/build.rs` so Ubuntu 22.04's `protoc 3.12.4` compiles proto3 `optional` fields (newer `protoc` releases accept the flag as a no-op).
- Updated `README.md`, [Install](../guide/install.md#requirements) and [Operations install](../operations/install.md#the-c-library-the-binary-needs) to state the 0.3.0 glibc 2.35 requirement alongside the historical 0.2.x note.

Verification: `scripts/ci-local.sh --deep` locally; the actual Ubuntu 22.04 / ARM64 runner build and `BUILDINFO` glibc check will be verified when the release workflow runs on GitHub Actions. CPU and Fake-engine tests are not native engine qualification.

# Release note: Fixes

- **Broader Linux glibc compatibility.** Both x86-64 and ARM64 release binaries are now built on Ubuntu 22.04 for glibc 2.35 or newer, so Ubuntu 22.04 and Debian 12 run them without a loader error or weak-version warning.
