# CapyCTL 0.4.0

CapyCTL 0.4.0 adds asynchronous video generation for custom engines
(`api: videos`), declared `model.draft`, capability-probed `cache_salt`
prefix-cache isolation, and native `ple_file` / lazy Engram disk tables /
bounded `--moe-cache-mib` sizing for llama.cpp, role-document and CLI
configuration for engine installation jobs, install-prefix registration for
source-built llama.cpp, and remote drafter sizing and unarmed multi-node stop
fixes.

## Remarks for people upgrading to 0.4.0

- **Back up stopped role state before upgrading.** 0.4.0 advances the store
  schema from stamp **70** (0.3.0–0.3.2) to **stamp 72** (adding
  `launch_cache_salt` in migration 71 and `video_jobs` in migration 72;
  `capyctl preflight --state-dir DIRECTORY --role standalone --json` reports
  `binary.store_max: 72`). Once opened by 0.4.0, a store cannot be reopened by
  any 0.3.x binary; rollback requires the pre-upgrade backup.
- **Custom video engines and downgrade.** Before rolling back to a release
  older than 0.4.0, remove every `api: videos` custom engine with
  `capyctl engine remove`. Earlier releases reject `custom-engines.yaml` when
  any manifest carries `api: videos` or `max_concurrent_jobs`.
- **Built-in engines refuse `api: videos`.** Video generation in 0.4.0 is
  supported on custom engines (`capyctl engine add --custom`) whose manifest
  declares `api: videos`, non-empty `inputs`, and a `health` path. Native
  built-in engines remain refused with `capability_missing:videos`.
- **What was verified live before this release.** CPU and Fake-engine tests are
  not native engine qualification. Before this release, two live checks ran on
  real hardware against `0.4.0-dev` builds with isolated state and model
  directories:
  - **Asynchronous video generation (`api: videos`) on unified-memory GB10
    (`aarch64`, 2026-12-15, commit `726f96f2`):** ran an isolated standalone
    role with a custom `api: videos` HTTP wrapper for Vidu S3 Avatar Mini
    (`inputs: [text, image, audio]`, `max_concurrent_jobs: 1`, `/idle` JSON
    signal, per-launch bearer key) alongside native vLLM 0.34.0
    (`qwen3-4b-instruct`). Verified native refusal (`capability_missing:videos`,
    exit 5), pre-activation refusals while stopped (`400 input_unsupported`,
    `400 video_callback_disabled`, `400 api_mismatch`), `/v1/models`
    `capyctl.inputs` discovery, cross-key isolation (`404 video_not_found`),
    `409 video_not_ready` during rendering, real GB10 GPU render completion in
    `306.3 s` (`1,006,546` bytes, SHA-256 verified, private `0700`/`0600`
    staging under `server/video_artifacts/`), GPU reclamation by vLLM 0.34.0
    (`12,453 MiB` GPU compute, `0.14 s` chat completion) followed by post-stop
    `GET /v1/videos/{id}/content` (`200 OK`, `ffprobe` verified `h264` + `aac`,
    `2.041667 s`) while the video engine remained stopped, live in-progress
    cancellation (`2,494 MiB` -> `cancelled`, `0` GPU processes), staged file
    deletion + `410 video_expired`, and clean `SIGTERM` shutdown (`0` GPU
    processes).
  - **Installation job settings (`engine_install`) on one 16 GiB discrete-GPU
    x86-64 laptop (2026-12-10, commit `c0778b34`):** verified YAML,
    environment and CLI flag precedence across standalone and host+server
    roles, installing `vllm==0.35.0` (201 packages, 14.3 GB), serving an
    authenticated Qwen3-4B chat completion, building llama.cpp from source with
    configured tool directories (40 minutes, CUDA toolkit 13.5), and removing
    all four installation jobs cleanly (`disk_bytes: 0`).
- **What is NOT yet verified live (and must not be treated as qualified).**
  CPU and Fake-engine tests are not qualification:
  - **`api: videos` remaining live checks:** discrete-GPU host qualification,
    live TTL expiry sweep timing, and live allowlisted webhook callback
    delivery (callbacks default off in standalone).
  - **llama.cpp `model.draft`, `cache_salt`, and `ple_file` / lazy-mode / MoE-cache sizing:**
    live speculative decoding qualification with `model.draft`, live `cache_salt`
    isolation checks, and live GB10 qualification of native `ple_file` /
    `--lazy-mode on` / `--moe-cache-mib` profiles remain owed.
  - **Source-built llama.cpp end-to-end install check:** running a fresh
    `capyctl engine install` on the llama.cpp source example, registering the
    printed `<op>/prefix` directly with `capyctl engine add`, and serving a
    request from that profile remains owed.
  - **Remote multi-node drafter sizing and unarmed stop:** live multi-node vLLM
    external drafter qualification remains separate.
- **What to report.** File issues with `capyctl version --json`, host OS and
  glibc version, GPU model, and redacted command or log output.

## Requests

- **Asynchronous video generation for custom engines (`api: videos`).** Custom
  engines registered with `api: videos` now expose `POST /v1/videos` (JSON and
  multipart uploads), `GET /v1/videos/{id}`, `GET /v1/videos/{id}/content`, and
  `DELETE /v1/videos/{id}` with declared input gating (`text`, `image`, `audio`,
  `video`), key-isolated job access, bounded private artifact staging that
  releases GPU capacity immediately upon completion, TTL cleanup, and opt-in
  SSRF-hardened completion webhooks (`callback_url`). Built-in native engines
  remain refused with `capability_missing:videos`. See
  [Video models](../guide/deploy.md#video-models),
  [Video requests](../guide/requests.md#video-requests), and the runnable
  reference adapter under
  [custom-video-engine](../examples/custom-video-engine/README.md).
- **Capability-probed `cache_salt` prefix-cache isolation on llama.cpp.**
  Launches probe llama-server's `/props` endpoint and persist launch-scoped
  `cache_salt` support in the store so chat requests with `cache_salt` are
  forwarded when the build supports it and refused otherwise.

## Engines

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
- **`model.draft` for llama.cpp.** `engine: llamacpp` deployments now support
  `model.draft` (`type: huggingface` or `type: local`) and optional
  `engine_config.llamacpp.draft_gguf_file`, counting draft GGUF weights in
  sizing and rendering `--model-draft` automatically without requiring
  `security.approved_paths`.
- **Native llama.cpp `--ple`, lazy Engram tables, and bounded MoE LRU caching.** Set
  `engine_config.llamacpp.ple_file` to attach a checkpoint-local per-layer embedding / Engram
  shard (`--ple`), pass `--lazy-mode on` to exclude disk-streamed `per_layer_token_embd.weight`
  tables from resident weight sizing, and combine `--cpu-moe --moe-cache-mib <N> --no-host`
  (without `--load-mode dio`) to bound routed MoE expert weights to the GPU LRU cache budget.

## Fixes

- **Source-built llama.cpp registers from its install prefix.** A llama.cpp
  installation built through `capyctl engine install` now installs its shared
  libraries into `<prefix>/lib` with `$ORIGIN/../lib` in its runpath so
  `llama-server --version` and launches find `libllama-server-impl.so` under a
  cleared environment, and `capyctl engine add` accepts the `<prefix>`
  directory that `engine install status` prints.
- **External drafter checkpoint sizing on remote hosts.** Remote
  `DigestCheckpoint` responses now include external drafter `total_bytes`
  alongside `weights_bytes`, preventing host control sessions from being
  rejected with `host session authorization failed` after sizing.
- **Stopping an unarmed multi-node deployment.** `capyctl stop deployment` now
  cancels a multi-node group activation immediately during checkpoint sizing or
  `Prepare`, releasing member resources and ports so `delete` does not wedge.
- **Already shipped in 0.3.2.** LMCache 0.6.x over gRPC, vLLM 0.35.0 and
  SGLang 1.0.0 verified, the KV grant refusal before launch, the LMCache option
  check and the memory refusal texts were released in
  [0.3.2](../operations/release-notes-0.3.2.md) and are not new in this release.

## Documentation

- **Video generation guides and example.** Added guides for video deployments,
  custom engine manifests, `/v1/videos` requests, error codes, settings, and
  staged artifact retention alongside a runnable custom video engine example in
  [docs/examples/custom-video-engine](../examples/custom-video-engine/README.md).
- **Already shipped in 0.3.1.** The guides and examples for engine
  installation, named inference keys, desktop grants, harness set-up and
  upgrading to 0.3.0 were released in
  [0.3.1](../operations/release-notes-0.3.1.md) and are not new in this release.
