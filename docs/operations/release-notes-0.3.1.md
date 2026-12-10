# CapyCTL 0.3.1

CapyCTL 0.3.1 is a documentation release for the 0.3 line. The guides for the
features 0.3.0 added were written after 0.3.0 was tagged, and the published
guides are built from a release's tag, so they could not reach the site
without a new release. The binary behaves as 0.3.0 does; only its version
differs.

Upgrade from 0.3.0 is a binary replacement. The store schema and migration
sequence (stamp 70) are unchanged: 0.3.1 adds no migration, so a store opened
or created by 0.3.1 can be opened by 0.3.0 again. Coming from 0.2.x, the
[0.3.0 release notes](release-notes-0.3.0.md) and
[Upgrading to 0.3.0](install.md#upgrading-to-030) still apply in full,
the backup before the one-way store migration included. Do not open 0.3.x
state with a development build from `main`: a later minor release may migrate
it beyond what any 0.3.x binary can read.

## Remarks for people upgrading

- **No behavior changes.** 0.3.1 changes documentation, adds two example
  files and one test that reads them. No command, setting, stored format or
  wire format differs from 0.3.0.
- **What was checked live.** The checks recorded in the
  [0.3.0 release notes](release-notes-0.3.0.md) were run on 0.3.0 and its
  pre-release builds. 0.3.1 changes no code they exercise, and they were not
  repeated. The limits listed there still hold: each harness check is one
  prompt on one engine and one model, and no tool-call round trip or
  parked-model wake went through a harness. CPU and Fake-engine tests are not
  qualification.
- **Not verified in the new guides.** The system-service upgrade commands in
  the install reference were not run against a system installation. The
  steps of an engine installation after confirmation are described from the
  2026-12-09 live record, not from a new run.
- **Three installation settings are environment variables only.**
  `CAPYCTL_INSTALL_PYTHON_VERSION`, `CAPYCTL_INSTALL_PYTHON_EXECUTABLE` and
  `CAPYCTL_INSTALL_TOOL_DIRECTORIES` have no YAML or flag form in 0.3.x. The
  [configuration reference](configuration.md#installation-jobs) now says so.

## Documentation

- **Engine installation.** [Engines](../guide/engines.md#prepare-an-engine)
  has a reference for the installation file (every field, the lock file's
  roles, standard and strict mode, archives, source builds), the enforced
  memory limits and a walk-through from preview to uninstall.
  `docs/examples/engine-install/` holds two installation files: the published
  vLLM 0.35.0 wheel in standard mode and a llama.cpp source build. The
  installation job's settings, root and fixed ceilings are in the
  [configuration reference](configuration.md#installation-jobs).
- **Named inference keys.**
  [Network access](network-access.md#named-keys) shows `create`, `list` and
  `revoke` with their output, a request with a named key, the refusal after
  revocation, the scripted form and the 16-key limit.
- **Desktop grants.** [Desktop integrations](../guide/desktop.md) follows one
  grant from `authorize` to `revoke`, with what each scope adds and the
  per-grant request budgets. The pages no longer say the feature is outside
  the release.
- **Harness set-up.** [Configure a coding agent](../guide/harnesses.md) lists
  the three recorded live checks and what they did not cover, shows
  `--dry-run` and `--status` output and the remote forms with `--key-file`
  and `--key-stdin`, and says the role writes its `router_selection` events
  to standard error.
- **Upgrading to 0.3.0.** [Install](../guide/install.md#upgrading-to-030)
  and the [install reference](install.md#upgrading-to-030) give the order of
  steps, the backup, the preflight report before the first start and what
  changes for a 0.2.x installation.
- **Corrections.** [Errors](../guide/errors.md) and
  [Requests](../guide/requests.md) described the 0.2.x behavior for a second
  role on one state directory (`controller_owned`, exit 6), an oversized
  llama.cpp embedding input (HTTP 400 `engine_rejected`) and the glibc floor
  (2.35). The guide index linked the 0.2.3 notes as the latest release, and
  sample output showed 0.2.3. The 0.3.0 notes now record the OpenCode 1.19.6
  harness check among the verified items.
