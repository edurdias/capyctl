# Status: Role-setting refusals use the configuration error code — 2026-12-02 (branch `fix/role-setting-refusal-code`)

Issue #355 corrects invalid server, host and standalone role settings to report
`invalid_config` and exit 2, rather than `internal` and exit 13. The diagnostic
names the field, rejected value and allowed range or rule. YAML, `--set` and
environment overrides use the same classification. A single out-of-range value
is not an `unsupported_combination`, and a role-setting refusal has no
`deploy:` prefix. Genuine conflicting settings retain
`unsupported_combination`; genuine internal, storage and I/O faults retain
`internal`.

**Host startup changes:** a host role whose declared resource policy is out of
range now refuses to start with `invalid_config` and exit 2. Before this fix,
a unified or GPU-less host could start with that policy, but the server refused
its initial inventory and ended the session. It could not hold a working session.
A host without a declared resource policy keeps its existing startup behavior.

The governing requirements are [SPEC §15.2–§15.3](../SPEC.md#15-configuration-model-and-generated-defaults)
and [T03](../SPEC.md#20-acceptance-test-matrix): invalid explicit configuration
must fail clearly before side effects, without fallback or overwriting the
file. T01 covers role startup; T02 covers the separate missing-implicit-config
case. Regression coverage checks every role through YAML, `--set` and generic
environment overrides, named group-timeout environment overrides where supported,
field/value/range diagnostics, real conflicts and retained internal errors.

I checked the restart policies of all six shipped systemd units: server, host
and standalone, in both the system and user directories. Every unit has
`Restart=on-failure` and prevents restart on exits 2, 3 and 5; both host units
also prevent restart on exit 14. Exit 13 is not prevented, so it restarts under
that policy. This agrees with the [installation exit guidance](../operations/install.md#exit-codes-and-restarts).
Classifying a configuration refusal as exit 2 therefore avoids a restart loop
for a value that cannot heal by restarting. No unit changes are needed or made.

CPU and Fake-engine tests are not qualification. No host or engine qualification
is claimed or needed for this error-classification correction; native-engine
qualification remains separate.

# Release note: Fixes

- **Invalid role settings stop with exit 2.** Server, host and standalone reject
  invalid settings as `invalid_config`, with the field, rejected value and
  allowed range or rule, consistently for YAML, `--set` and environment overrides.
  The shipped services do not restart on this configuration error. Real internal
  failures still use exit 13.
