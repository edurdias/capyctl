# Status: guides and examples for the 0.3.0 features — 2026-12-09 (branch `docs/0.3.0-feature-guides`)

A review of the documentation against what 0.3.0 shipped found features
described only in the release notes, three statements that 0.3.0 made wrong,
and no example file for engine installation. This change fills those gaps.
Command output in the new sections was captured from the published 0.3.0
`x86_64` binary on one discrete-GPU machine, in a private state directory that
was removed afterwards; host names and home paths are replaced with
placeholders, and no key or token is shown.

- **Engine installation** ([Engines](../guide/engines.md#prepare-an-engine)).
  A reference for the installation file (every field, the lock file's roles,
  standard and strict mode, archives, source builds), the enforced memory
  limits, and a walk-through from preview to uninstall. The preview, cancel,
  list and uninstall output is captured; the steps after confirmation are
  described from the 2026-12-09 live record in the release notes and are not
  a new run. Two example files are added under
  `docs/examples/engine-install/`: the published vLLM 0.35.0 wheel in standard
  mode, and a llama.cpp source build. A test in `capyctl-config` loads and
  previews both, so they cannot drift from the schema. The section on saved
  TensorRT-LLM profiles says what 0.3.0 still reads and what it refuses. A
  sentence that said the enforcement tests never run was wrong and is
  replaced.
- **Installation job settings**
  ([Configuration](../operations/configuration.md#installation-jobs)).
  `CAPYCTL_INSTALL_PYTHON_VERSION`, `CAPYCTL_INSTALL_PYTHON_EXECUTABLE` and
  `CAPYCTL_INSTALL_TOOL_DIRECTORIES`, the installation root and the fixed job
  ceilings are now documented. These three settings exist only as environment
  variables. That is recorded as it is; giving them YAML and flag forms is a
  code change for another pull request.
- **Named inference keys**
  ([Network access](../operations/network-access.md#named-keys)). Captured
  `create`, `list` and `revoke` output, a request with a named key, the
  refusal after revocation, the scripted form and the 16-key limit.
- **Desktop grants** ([Desktop integrations](../guide/desktop.md)). The pages
  said the feature was not part of 0.2.0; they now say it is available from
  0.3.0. A new section follows one grant from `authorize` to `revoke` with
  captured output, the capabilities each scope adds, the per-grant request
  budgets and the one recorded park and wake against a real engine.
- **Harness set-up** ([Configure a coding agent](../guide/harnesses.md)). The
  statement that no adapter had a recorded live check is replaced with the
  three 2026-12-09 checks and the list of what they did not cover. Real
  `--dry-run` and `--status` output and the remote forms with `--key-file`
  and `--key-stdin` are added.
- **Upgrading to 0.3.0** ([Install](../guide/install.md#upgrading-to-030),
  [install reference](../operations/install.md#upgrading-to-030)). The order
  of steps, the backup the one-way store migration needs (stamp 66 to 70),
  the preflight report before the first start, and what changes for a 0.2.x
  installation: TensorRT-LLM, the `default` key, offline model loading and
  the glibc 2.35 floor. `capyctl version` output and the prerelease marker
  are shown.
- **Errors and requests.** The exit-6 `controller_owned` result of a second
  role on one state directory, and the oversized llama.cpp embedding input
  that 0.3.0 answers as HTTP 400 `engine_rejected`, were still described with
  their 0.2.x behavior in [Errors](../guide/errors.md) and
  [Requests](../guide/requests.md). The glibc paragraph there named 2.39.
- **Guide index.** Links to named keys and the desktop guide; the harness
  entry names OpenCode.

Not verified by this change: the system-service upgrade commands were not run
against a system installation, and the steps of an engine installation after
confirmation were not repeated. The published guides are built from the
`v0.3.0` tag, so these pages appear in the unreleased edition of the site
until the next patch release.

CPU and Fake-engine tests are not qualification. This change adds
documentation, two example files and one test that reads them.

# Release note: none
