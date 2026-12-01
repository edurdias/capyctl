# Status: TensorFold 1.3.7 source audit — 2026-12-01 (branch `audit/tensorfold-1.3.7`)

The owner's 2026-12-01 decision targets the compiled TensorFold 1.3.7 release
for 0.2.0. The accepted amendment to [ADR 0039](../design/adr/0039-tensorfold-1.md#amendment-a2-2026-12-01-native-137-compatibility-not-certification)
compares the 1.2.6 and 1.3.7 tagged interfaces and reads the 1.3.0–1.3.7
release notes. It records fifteen added serve options, unchanged schema 1
capabilities, additive discovery and metrics, cancellation's upstream-id
limitation, default scheduling/cache/memory changes, and the published
Linux aarch64/x86_64 archive names and checksums. The install guide verifies
the archive and its complete root before registration.

Native policy now closes config-file and inherited-listener indirection,
CORS/proxy/control-policy overrides, PP and the incompatible confidential
switch. Environment approval cannot restore request journals, reply logs,
content traces, external model/library/capture paths or rank aliases.
Zero retention also refuses folded-memory saves/journals, route traces and
managed voice catalogs. Ordinary diagnostic, image-budget, cache-key,
reasoning and connection-limit switches still pass through deliberately.
The native fake covers 1.3.7's common launch and HTTP contract; adapter tests
keep parked work unknown, distinguish open connections from model work and
retain uncertain cancellation settlement. ADR 0025's declared Ready cap
and reserve 2, single-GPU/no-group refusal codes and typed refusals remain.

Before the fix, the focused native config suite had nine passes and three
failures: it accepted config indirection, the request journal and folded
memory under zero retention. The regression tests cover those paths plus
explicit approvals, ordinary options and adapter behavior. After the fix,
the focused native suites pass 34 tests. The required workspace build,
five-package all-target test run (3,184 distinct passed, two ignored, no
failures; the nested owned-state child summary is excluded), workspace
all-target Clippy with warnings denied, and `cargo fmt --all` pass. All
Cargo checks used the locked dependencies and four jobs; the build target
was removed afterwards.

No engine archive was downloaded or run and no engine environment was created. No published
1.3.7 capabilities capture was found, so no invented or relabeled fixture
is added. The actual document and every TF1–TF14 live row, listed explicitly
in the amendment, remain owed on aarch64 and x86_64. Certification tables
are unchanged. CPU and Fake-engine tests are not qualification.

# Release note: Fixes

- **TensorFold native 1.3.7 audit.** The newest compatibility target keeps
  CapyCTL's listeners, model identity, memory cap and zero-retention rules
  closed against the release's new options. Installation instructions cover
  checksum-verified aarch64 and x86_64 archives. Native 1.3.7 remains
  uncertified until its recorded live checks pass.
