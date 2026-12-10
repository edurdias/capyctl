# Status: Installation job settings three ways — 2026-12-09 (branch `feat/install-settings-three-ways`)

Owner rule 2026-09-25 (every setting as YAML, flag and variable; flag >
environment > YAML > default) applied to the three installation job settings
of ADR 0044, which had only their variables. ADR 0044 gains a dated amendment.

- **Settings.** `engine_install.python.version`,
  `engine_install.python.executable` and `engine_install.tool_directories` in
  a host document (under `host:` in a standalone document);
  `--install-python-version`, `--install-python-executable` and
  `--install-tool-directories` on `start host` and `start standalone`; the
  `CAPYCTL_INSTALL_*` variables unchanged. They are named settings, so `--set`,
  `CAPYCTL_SET__…` and `capyctl config show` know them.
- **One resolver.** `capyctl_config::install_settings` resolves each setting
  on its own, through the layers the model settings already use, for a host
  and for standalone alike. The resolved block is written into the host
  document, kept across a live reload, and accepted but unused when a
  deployment is resolved. The installation service takes the resolved values
  and no longer reads the process environment for them.
- **Failure behavior kept.** The role carries the values as written. Each
  installation request checks them and refuses with the codes it had
  (`python_unavailable` for one Python setting without the other or a relative
  path; the plan's refusal for a bad tool directory). Only a block of the
  wrong shape refuses the start.
- **Empty is unset.** An empty `CAPYCTL_INSTALL_TOOL_DIRECTORIES` used to be
  read as one empty directory, which every installation plan refused; it now
  means the default, as an empty flag or an empty YAML list does.
- **Local preview.** `capyctl engine install --file F --preview` takes
  `--python-version` and `--python-executable`, ahead of the two Python
  variables. They are refused with `--host` or `--confirm`.

Tests, each failing before the change: precedence, empty values, carried
wrong values and the published block (`install_settings`, `model_settings`,
`setting_overrides` and `engine_settings` unit tests and
`tests/install_settings.rs` in `capyctl-config`, the last of which parses the
YAML example of the settings guide); the installation service using the
resolved values, an environment-only role and the request refusals
(`service_tests.rs`); the flags, the local preview, a host's load and a
standalone role's own preview through the management API (`capyctl-cli`). The
existing environment-only round trip through a standalone role still passes.

CPU and Fake-engine tests are not qualification. No installation was
confirmed and no engine was started for this change. Still needed live: on a
host and on a standalone role, a confirmed `python_wheel` installation whose
interpreter comes from the document and from the flags, and a build whose
tools come from a `tool_directories` list.

# Release note: Engines

- **Installation settings in the document and on the command line.** The
  interpreter and tool directories that `capyctl engine install` jobs use can
  now be set as `engine_install` in the role document or with
  `--install-python-version`, `--install-python-executable` and
  `--install-tool-directories` on `capyctl start host` and
  `capyctl start standalone`, as well as by the `CAPYCTL_INSTALL_*` variables.
  A flag wins over the variable, which wins over the document. A local
  `--preview` takes `--python-version` and `--python-executable`. An empty
  `CAPYCTL_INSTALL_TOOL_DIRECTORIES` now means the default instead of refusing
  every installation plan. See
  [Installation jobs](../operations/configuration.md#installation-jobs).
