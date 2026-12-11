# Status: 0.3.2 is published; its notes and runbook entries are on `main` — 2026-12-11 (branch `docs/release-notes-0.3.2-to-main`)

0.3.2, a fix release for the 0.3 line, was published on 2026-12-11 from
`release/0.3` (tag `v0.3.2`, commit `1988823d`). It carries #467, #468, #469
and #470 (backported as #471): LMCache 0.6.x over gRPC, vLLM 0.35.0 and
SGLang 1.0.0 verified, a vLLM KV grant below one context refused before
launch, an LMCache option under a condition refused at admission, and
memory refusals that name the setting to change.

- **On `main`.** The 0.3.2 notes
  ([release-notes-0.3.2.md](../operations/release-notes-0.3.2.md)) and the
  runbook entries below are taken from the release branch unchanged. The five
  change files they came from are removed from `main`, so assembling the next
  minor does not present them as new or repeat their entries. `AGENTS.md`
  names 0.3.2 as the latest release, and the guide index, the sample output
  that names a version, the upgrade example and the installer's usage comment
  show 0.3.2.
- **Build and packaging.** The Release build workflow built both
  architectures from `1988823d` with Rust 1.99.0. `CAPYCTL_VERIFY_STRICT=1
  scripts/verify-packaging.sh` passed on an `x86_64` machine and on an
  `aarch64` GB10 host (CPU only), each with no `FAIL` and no `SKIP`, 120
  installer checks, and a glibc floor of 2.34 in `BUILDINFO`. Both runs used
  the pinned shellcheck 0.11.0; shellcheck 0.12.0 reports SC2337 in the
  packaging scripts.
- **Release install check (`releasing.md` step 5).** On the draft, the
  `x86_64` archive (`sha256:ef7fdd08…639d0f`) was installed with `install.sh
  --version v0.3.2` from a local copy of the release assets into a private
  prefix, and `capyctl version` reported commit `1988823d`. On one machine
  with an NVIDIA GeForce RTX 4090 Laptop GPU (16 GiB), that binary passed
  `P3-sglang100` (SGLang 1.0.0) and `P3-vllm035` (vLLM 0.35.0, KV grant
  4,800 MiB), each with Qwen3-4B at 32,768 tokens: register, ready, collected
  and streamed chat, deep park and wake with a passing canary, verified stop.
  The `aarch64` archive has its packaging checks but no native-engine request
  of its own.
- **Site.** After publishing, the site workflow ran from `main`.

This change is documentation only: no code, version, tag or release changes
on `main`. CPU and Fake-engine tests are not qualification.

# Release note: Fixes

- **Already shipped in 0.3.2.** LMCache 0.6.x over gRPC, vLLM 0.35.0 and SGLang 1.0.0 verified, the KV grant refusal before launch, the LMCache option check and the memory refusal texts were released in [0.3.2](../operations/release-notes-0.3.2.md) and are not new in this release.
