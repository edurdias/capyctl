# Status: LMCache option check refuses a guarded declaration — 2026-12-10 (branch `fix/lmcache-option-guard`)

Fixes issue #464, the known limit recorded in ADR 0034 amendment A6 (owner
decision 2026-12-10, on merging #461). The LMCache source-shape check
(`crates/capyctl-agent/src/lmcache_install.rs`, `option_choices`) reads the
one `add_argument` call that names `--transport` (or
`--supported-transfer-mode`) and its literal `choices` from
`lmcache/v1/multiprocess/config.py` without evaluating the code, so a
declaration behind a condition that is false at run time read as offered and
the server failed at start instead of being refused at admission.

- The tokenizer now records where each logical line starts and its
  indentation. A declaration counts only when its call is a whole statement
  (`a.b.add_argument(...)` alone on its logical line) whose enclosing blocks
  are only `def` or `class` bodies. One nested under `if`, `else`, `try`,
  `with` or a loop, on a one-line `if ...:`, or inside an expression reads as
  undeclared and fails closed, as an unreadable declaration already did
  (`check_failed`: "declares no --transport option with choice ...").
- [ADR 0034](../design/adr/0034-lmcache-by-default.md) amendment A6's
  known-limit note is updated in place.

Tests: `lmcache_check_refuses_a_transport_declared_under_a_condition` (T45)
in `crates/capyctl-agent/tests/lmcache_install.rs` fails before the change
(an `if HAS_GRPC:` declaration read as offered) and passes after; it also
covers `try`/`else`, a loop, `with`, an expression statement, a completed
block before the declaration, a line continuation, a guarded declaration of
another option, and the released 0.5.6, 0.5.7, 0.5.8 and 0.6.0rc1 fixtures
for both engines and both transfer modes. The existing 31 LMCache install
tests pass. CPU and Fake-engine tests are not qualification; no live check is
needed beyond the existing LMCache rows, since the released declarations read
as before.

# Release note: Fixes

- **LMCache admission refuses an option it cannot show is offered.** When the installed LMCache declares its request transport or transfer-mode option inside a condition, CapyCTL now refuses the launch at admission (`check_failed`) instead of starting a server that may not accept the option. Released LMCache 0.5.6 through 0.6.0rc1 are unaffected.
