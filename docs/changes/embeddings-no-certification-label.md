# Status: Embeddings deployment labels removed — 2026-12-03 (branch `fix/embeddings-no-certification-label`)

I applied the owner decision recorded in the 2026-12-03 amendment to ADR 0036: embeddings deployments have no certified or uncertified status for now. SPEC §15.1 and T47 no longer require the label. Status text shows `API     embeddings`; the `certification` JSON field is gone from effective configuration, status and the management API, with no compatibility shim. Repository consumers use the API kind rather than a version-derived label.

The guides name the embedding live-row engine versions and will name a model and engine pair once its rows pass; no model has passed all its rows yet. I documented the existing chat-style embeddings memory reservation pending issue 349, engine-specific over-long input errors (issue 350), and the observed llama.cpp 1.1.0+1715275 Korean and Hindi BERT tokenizer behavior (issue 351). No sizing, error mapping or engine behavior changed.

I also reworded the controller guide's asynchronous stop explanation so the documentation command checker does not read the rejected `--wait` option as a runnable command. The CLI reports exit 2 and "nothing was stopped" when it is passed; the guide directs the caller to poll status.

Verification: formatting passed; the config, CLI and management crates passed 1,650 tests, the focused embeddings contracts and live-harness status test passed, and the web UI passed 283 tests and built. The documentation passed 55 tests, built, and passed its links, commands, hero and size checks. Its voice check still reports existing vocabulary outside this change; the new embeddings text adds no such failure.

The fast gate passed under `flock /tmp/capyctl-ci-local.lock scripts/ci-local.sh`, including workspace clippy with warnings denied, unit tests, runtime tests, shellcheck, installer and change-file tests, and web lint, type checks, tests and build.

CPU and Fake-engine tests are not qualification. The full deep suite is owed before merge; live rows remain necessary to establish model and engine results.

# Release note: Fixes

- **Embeddings status without version-derived labels.** Embeddings deployments no longer show certified or uncertified in status. The `certification` field is removed from JSON and the management API. The guides explain the deployment checks, live-row versions, current memory reservation and engine input limitations.
