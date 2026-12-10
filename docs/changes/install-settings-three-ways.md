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

## Live check, 2026-12-10

One x86-64 laptop with a discrete 16 GB GPU, the release build of commit
`c0778b34` (`0.4.0-dev`), every role in a private run directory with its own
`XDG_DATA_HOME`. No `CAPYCTL_INSTALL_*` variable was set unless stated.
`memory_enforcement` was `bounded_parallelism_only` throughout.

- **Document, standalone.** `host.engine_install` named Python 3.12.13, its
  interpreter and three tool directories; `capyctl config show` listed the
  three as `yaml`. The role's preview of the `vllm==0.35.0` example used that
  interpreter. The confirmed job ended `installed`: 201 packages, 99,110
  manifest entries, 14.3 GB, and a `pyvenv.cfg` whose home is the named
  interpreter. Registered with `engine add`, it started Qwen3-4B at 16,384
  tokens (startup 13.2 GiB) and answered one authenticated chat completion:
  `READY`, `stop`, request `01M9GC99BQ7JWH5M99YM3XJ0A7`.
- **Flags, host.** A host joined to a server on the same machine. Its
  document named 3.12.3 and `/bin`, its environment 3.11.16 and `/usr/bin`,
  its flags 3.12.13 and `/usr/bin:/bin`. `config show` listed the
  environment's values as `env`; the preview through the server showed the
  flags' values, and the confirmed job ended `installed` with the same counts
  and the 3.12.13 interpreter.
- **Tool directories, source build.** CMake 4.5.1 was in neither `/usr/bin`
  nor `/bin`. With its directory in the document's list, the llama.cpp source
  example (its `cmake` version set to 4.5.1) fetched its source and ran that
  CMake, which stopped at `No CMAKE_CUDA_COMPILER could be found`: `nvcc` was
  in no listed directory. After a restart with `--install-tool-directories` adding the
  toolkit's `bin` (the flag over the document's list, the interpreter still
  from the document), the job ended `installed` in about 40 minutes (CUDA
  toolkit 13.5, 1.6 GB).
- **Removal.** `engine uninstall` removed all four operations (113,262
  entries and 14.0 GB for each vLLM environment); each record showed
  `disk_bytes: 0` and the run directory was deleted.

Found on the way, not part of this change and not fixed here: the source
build's result could not be registered. `engine add` refused the `prefix`
directory that status names (`engine_unsupported`: no `llama-server` at its
top level), and `prefix/bin/llama-server` failed the version check because it
does not find `libllama-server-impl.so` in `prefix/lib`. No request was served
from the source build.

Not checked live: a role that states the settings only through its
environment (unchanged behavior, covered by the tests), strict mode, a
delegated cgroup, aarch64, and a reload. One machine on one date is not
general qualification, and CPU and Fake-engine tests are not qualification.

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
