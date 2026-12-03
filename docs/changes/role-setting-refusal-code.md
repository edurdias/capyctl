# Status: Role-setting refusals use the configuration error code — 2026-12-02 (branch `fix/role-setting-refusal-code`)

Issue #355 corrects invalid server, host and standalone role settings to report
`invalid_config` and exit 2, rather than `internal` and exit 13. The diagnostic
names the field, rejected value and allowed range or rule. YAML, `--set` and
environment overrides use the same classification. A single out-of-range value
is reported as `invalid value`, and a role-setting refusal has no
`deploy:` prefix. Genuine conflicting settings retain
`unsupported combination`; genuine internal, storage and I/O faults retain
`internal`.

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

**Restart-policy follow-up:** pre-existing mismatches remain out of scope:
exit-2 device-policy and host journal, memory-inventory or boot-identity
failures may need a retry, while `profile_exists` (19) and
`insufficient_device_memory` (4) can restart without a configuration correction.
Review those classifications separately; this fix changes no units.

CPU and Fake-engine tests are not qualification. No host or engine qualification
is claimed or needed for this error-classification correction; native-engine
qualification remains separate.

# Release note: Fixes

- **Invalid role settings stop with exit 2.** Server, host and standalone reject
  invalid settings as `invalid_config`, with the field, rejected value and
  allowed range or rule, consistently for YAML, `--set` and environment overrides.
  The shipped services do not restart on this configuration error. Real internal
  failures still use exit 13.
  `capyctl validate config` now uses `invalid_value` for an out-of-range value;
  conflicting settings retain `unsupported_combination`.
- **Hosts validate before connecting.** Whenever a `resource_policy` block
  exists, host startup now validates the whole published document, including
  resource ranges, engine profiles, fingerprints, model-store settings, labels
  and memory-domain shape. Failures report `invalid_config` and exit 2; the
  shipped host service stays down until the document is fixed and the service
  is started again. Previously, on every host type (discrete, unified or
  GPU-less), these failures reached the server, which already refused them;
  the host stayed up, logged the refusal and kept reconnecting. A host without
  a `resource_policy` block keeps its previous startup behavior.
  Engines left running before a bad edit are not killed by this startup
  refusal: the shipped host units use `KillMode=process`, so those engines
  remain unattended until the host starts again
  ([service process handling](../operations/install.md#why-killmodeprocess)).
