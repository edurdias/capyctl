# Status: OpenCode live harness check on the 0.3.0 release binary — 2026-12-09 (branch `docs/0.3.0-feature-guides`)

Under [ADR 0052](../design/adr/0052-harness-setup.md) a harness is claimed only
after a real request through a real engine. `capyctl opencode` now has that
check, run on a binary built from the 0.3.0 release commit.

- **Setup.** One GB10 unified-memory host (`aarch64`, Ubuntu 24.04, glibc 2.39).
  The owner authorized stopping that host's serving software for the check on
  2026-12-09; it was stopped twice, for about six minutes each time, and was
  serving again after each run. The `aarch64` 0.3.0 archive (`75da757c`,
  `sha256:e8ab16c6…5871`) was installed from the draft release's assets with
  `install.sh` into a private prefix, with its own state directory and model
  directory. The engine was the host's existing llama.cpp build,
  `0.7.0+620d222`, registered with `capyctl engine add`; no engine environment
  was created or changed. The model was Qwen3-4B Q4_K_M (GGUF,
  `sha256:7485fe6f…fdf5`) with `context_length: 40960` and
  `max_concurrent_requests: 1`. OpenCode was the published `linux-arm64`
  binary of 1.19.6, checked against its registry integrity value and kept in
  the run directory.
- **Release install check (`releasing.md` step 5).** The deployment reached
  Ready within twelve seconds of the deploy command (startup 17.2 GiB) and an authenticated
  `/v1/chat/completions` request returned the expected word with finish reason
  `stop`. This is the first native-engine request served by a 0.3.0 binary; the
  `x86_64` archive has its packaging checks but no native-engine request of
  its own.
- **Harness check.** `scripts/live/harness/check.py opencode` exited 0:
  `harness_version` 1.19.6, `engine` `llamacpp`, `engine_version`
  `0.7.0+620d222`, `installation_digest` `sha256:68aefe71…8b16`,
  `capyctl_request_id` `01M9E8J2W846Z7576QM4N6Y10H`,
  `revoked_key_refused: true`, `unrelated_settings_restored: true`. OpenCode
  returned the exact challenge nonce with 7,254 input tokens and finish reason
  `stop`.
- **First attempt.** The first run failed at the log match with `No matching
  request in the role log`, although OpenCode had returned the nonce. The role
  writes `router_selection` events to standard error and the run had passed
  only its standard output as `--request-log`. The second run captured both
  streams and passed. [Configure a coding agent](../guide/harnesses.md) now says
  so.
- **What this does not cover.** One prompt, one engine, one model, one host.
  No tool-call round trip and no parked-model wake went through OpenCode. The
  auto-compaction loop seen with OpenCode 1.18.33 on deployments with 16,384
  and 24,576 tokens of context was not retried with 1.19.6. vLLM and SGLang
  were not used for this check.
- **Clean-up.** The run directory (2.6 GB) was removed from the host and
  nothing else there changed.
- **Release notes.** The 0.3.0 remarks in
  [release-notes-0.3.0.md](../operations/release-notes-0.3.0.md) are corrected
  in the same pull request, so the draft release's description can be
  regenerated for the same release commit.

The same pull request brings the version references up to 0.3.0, which the
release preparation had left at 0.2.3: the guide index linked the 0.2.3 release
notes as the latest release, and the sample output in the README, the
single-machine and several-machines guides and the upgrade example in the
install reference showed 0.2.3. The README's capability list now names what
0.3.0 added. The published guides are built from the `v0.3.0` tag, so they
keep the old references until the next patch release; the unreleased edition
of the site shows the corrected ones.

CPU and Fake-engine tests are not qualification. This change is documentation
only.

# Release note: none
