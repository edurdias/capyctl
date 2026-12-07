# Status: Host publication validates runtime profiles without a resource policy — 2026-12-05 (branch `fix/host-publication-profile-validation`)

For issue #303 and SPEC §§4.2, 8.1, 12 (T03, T34), `host_publication::publish` now validates a publication's runtime profiles with `capyctl_config::effective::validate_host_runtime_profiles` whether or not the publication carries a `resource_policy`. Previously, typed runtime profile decoding ran only inside `normalize_host_policy` when `resource_policy` was present, so an incomplete profile missing `revision`, `args`, `env`, or `log_policy` was accepted and stored without a policy but refused with `MissingRequired` at `host.runtime_profiles.<name>.revision` with a policy.

The unit test `host_publication::tests::incomplete_available_profile_publication_is_independent_of_resource_policy` replaces the previous characterization test and verifies that omitting `revision`, `args`, `env`, or `log_policy` is refused with the same error code and field path in both cases and leaves prior publications untouched. A profile for an engine this release does not know (SPEC R01, T68, ADR 0038 amendment) is filtered out before either check, so a publication carrying one is no longer refused when it states a `resource_policy`, and is still accepted when it does not; only the profiles this release can run are approved. `host_publication::tests::an_unknown_engine_profile_is_skipped_with_and_without_resource_policy` covers both shapes.

CPU and Fake-engine tests are not qualification; this change needs no live check.

# Release note: Fixes

- **Consistent host publication validation.** Host configuration publications with incomplete runtime profiles are now refused with the same field error whether or not the publication includes a `resource_policy`.
