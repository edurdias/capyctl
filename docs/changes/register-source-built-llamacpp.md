# Status: Register source-built llama.cpp from its install prefix — 2026-12-10 (branch `fix/register-source-built-llamacpp`)

Fixes the two faults found during the 2026-12-10 live check of
`engine install` on a llama.cpp source build (ADR 0029 §2, ADR 0044 §5):

- **Install prefix resolution (`capyctl-agent`).** `engines::resolve` now
  accepts a non-Python CMake install prefix `<prefix>` whose real `bin`
  directory holds `llama-server` (matching the `<op>/prefix` path
  `engine install status` prints in `registration_command`), resolving it to
  `<prefix>/bin/llama-server` without traversing a symlinked `bin` directory or
  following a symlinked binary. Python environments are still resolved as
  Python environments, and fingerprinting already covers `<prefix>/lib`.
- **Installed shared-library RPATH (`capyctl-config`).** The CMake configure
  plan now passes `-DCMAKE_INSTALL_LIBDIR=lib` and
  `-DCMAKE_INSTALL_RPATH=$ORIGIN/../lib`, so an installed
  `<prefix>/bin/llama-server` and its shared libraries in `<prefix>/lib`
  (including `libllama-server-impl.so`) load under the cleared environment
  used by `engine add`'s version check and by engine launches, on both `lib`
  and `lib64` distributions.
- **Documentation.** Updated [ADR 0029](../design/adr/0029-llamacpp-engine.md),
  the [engines guide](../guide/engines.md#llamacpp) and the
  [error codes reference](../guide/errors.md).

Tests, each failing before the change and passing after:

- `a_llama_server_install_prefix_resolves` in `crates/capyctl-agent/tests/engines.rs`
  (resolving `<prefix>`, refusing symlinked `bin/llama-server` and symlinked
  `bin/`, and keeping Python environments treated as Python environments);
- `add_registers_llamacpp_from_its_install_prefix` in
  `crates/capyctl-cli/tests/engine_cli.rs` (end-to-end `engine add <prefix>`
  recording `<prefix>/bin/llama-server` and fingerprinting both `bin` and
  `lib`);
- `non_python_backends_have_closed_distinct_plans` in
  `crates/capyctl-config/tests/engine_install.rs` (asserting
  `-DCMAKE_INSTALL_LIBDIR=lib` and `-DCMAKE_INSTALL_RPATH=$ORIGIN/../lib` in
  the CMake configure invocation).

CPU and Fake-engine tests are not qualification. Live check still owed: run a
full `capyctl engine install` on the llama.cpp source example, register the
printed `<op>/prefix` directly with `capyctl engine add`, and serve a request
from that registered profile.

# Release note: Fixes

- **Source-built llama.cpp registers from its install prefix.** A llama.cpp
  installation built through `capyctl engine install` now installs its shared
  libraries into `<prefix>/lib` with `$ORIGIN/../lib` in its runpath so
  `llama-server --version` and launches find `libllama-server-impl.so` under a
  cleared environment, and `capyctl engine add` accepts the `<prefix>`
  directory that `engine install status` prints.
