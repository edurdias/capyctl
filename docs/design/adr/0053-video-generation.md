# ADR 0053 — Video generation models (`api: videos`, asynchronous `/v1/videos`)

**Status:** Accepted (owner decisions, 2026-12-09; scheduled for 0.4.0).
Nothing here is implemented yet; 0.2.x and 0.3.0 behavior, wire protocols, and durable schemas are unchanged.
**Amends (with the implementation):** `SPEC.md` §§6.1 (readiness of a video deployment), 7.2–7.3 (bounded disk quota for staged video artifacts), 10 (asynchronous `/v1/videos` contract, job-scoped leases, cancellation, and outbound completion callbacks), 13.3 (private artifact custody and outbound callback safety), 14/15.1/16 (a fifth `api` value `videos`, job timeouts, artifact store limits, and callback policy), 17 (video job and artifact metrics), and 20 (T76–T79); ADR 0017 (host capability `videos_v1`); ADR 0031 §2 (custom engine manifest `api: videos` with `inputs`, required `health`, and optional `max_concurrent_jobs`).
**Related:** [ADR 0013](0013-deployment-instances-and-placement.md), [ADR 0014](0014-deployment-engine-configuration.md), [ADR 0017](0017-version-skew-and-capability-gating.md), [ADR 0019](0019-discrete-gpu-and-network-endpoint.md), [ADR 0031](0031-custom-engines.md), [ADR 0035](0035-multi-gpu-one-host.md), [ADR 0040](0040-web-ui.md), [ADR 0041](0041-extraction-models.md), [ADR 0044](0044-engine-installation.md), [ADR 0050](0050-named-inference-keys.md), [ADR 0051](0051-engine-isolation.md).

## Context

Video generation models (text-to-video, image-to-video, audio-driven avatar video, and video-to-video editing) fit CapyCTL's core problem directly: a home or prosumer GPU machine cannot keep both large language models and video diffusion weights resident at once, so a controller must arbitrate memory, stop idle models, start a video engine on demand, and return the GPU when rendering ends.

Across the ecosystem (checked 2026-12-09), offline video generation APIs have largely converged on a single asynchronous three-step REST lifecycle:

1. `POST /v1/videos` — submit a render job and receive a job ID and initial status immediately.
2. `GET /v1/videos/{id}` — poll job status and progress until a terminal state.
3. `GET /v1/videos/{id}/content` — stream the finished `video/mp4` binary.

OpenAI's Videos API, OpenRouter's `/api/v1/videos` (which also adds optional `callback_url` webhooks and capability metadata), LiteLLM, vLLM-Omni, and SGLang Diffusion all expose this shape, with `DELETE /v1/videos/{id}` for cancellation or deletion. Multimodal conditioning fields still vary across model families (start/end frame anchoring, multi-image references, driving audio tracks, source videos, and model-specific controls). Real-time interactive video streaming (bidirectional WebSockets or WebRTC) has no common standard and is not in scope here.

A single standalone hardware observation illustrates the operational shape this contract must handle (recorded 2026-12-09 on one 121 GiB unified-memory GB10 machine running a patched single-GPU Vidu S3 Avatar Mini 19.2B INT8 backbone + 12.9B INT8 refiner with PyTorch SDPA fallback; standalone test only, **not** CapyCTL qualification): rendering 16.0 s of 1376×768 24 fps H.264 + AAC video took 726.85–735.38 s (~45 s per second of output) and peaked at 28.09 GB reserved GPU+RAM (26.86 GB allocated). Three consequences follow directly:

- A render takes minutes, not seconds, so an HTTP request lease tied to one open client connection is the wrong primitive.
- Running a real video render as a startup readiness probe would add minutes to every launch.
- Holding a video engine resident in GPU memory merely while waiting for a client to fetch a finished MP4 wastes tens of gigabytes of VRAM/RAM that chat, decision, embedding, or extraction deployments could reclaim immediately.

## Decision

### 1. Deployment declaration (`api: videos`) and custom-engine-first scope

`DeploymentApi` gains a fifth value, `videos`. It is part of the frozen revision and its identity, as ADR 0030 made `decisions` and ADR 0041 made `extractions`; revisions without `api` remain `chat` and keep their fingerprints.

In 0.4.0, resolution accepts `api: videos` **only on a custom engine** (ADR 0031) whose manifest declares `api: videos`. Every built-in native engine path (vLLM, SGLang, llama.cpp, TensorFold) is refused at resolution with `capability_missing:videos`. Native support for video-capable runtimes (such as SGLang Diffusion or vLLM-Omni) remains closed until separately audited, integrated, and live-qualified.

A video deployment keeps ADR 0031 §4 and ADR 0041 §1's scope:

1. **One machine.** A `topology` is refused (`group_shape_unsupported:custom` / one-machine rule).
2. **Restart instead of park.** Residency resolves `restart_only`; `deep` and `host_backed` are refused (`capability_missing:deep_park`).
3. **Explicit resources.** `resources` is required; `engine_config.memory`, `extra_args`, `accept_extra_args`, parsers (`tool_call_parser`, `reasoning_parser`), and `cache_salt` are refused.
4. **No LMCache.** LMCache resolves off, as for every custom engine.
5. **Single lifecycle owner (SPEC §1.2).** Each video model or variant is its own deployment. An engine's internal model-switching routes are never exposed through CapyCTL.

A host that implements this ADR advertises the capability **`videos_v1`** (ADR 0017). Placement of an `api: videos` deployment requires both `custom_engines` and `videos_v1`, refusing older hosts with `host_capability_missing:videos_v1` before any download or launch.

### 2. Custom engine manifest for `api: videos`

ADR 0031's closed manifest gains `api: videos`, required `inputs`, required `health`, and optional `max_concurrent_jobs`:

```yaml
kind: custom_engine
schema_version: 1
api: videos
inputs: [text, image, audio]       # required non-empty subset of [text, image, audio, video]
version: "1.0.0"
args: [--host, "{host}", --port, "{port}", --model-root, "{model_dir}", --served-name, "{served_name}"]
health: /health                    # required for api: videos (§4)
max_concurrent_jobs: 1             # optional positive integer, default 1
idle:                              # optional; recommended for cancellation quiescence
  url: /metrics
  gauges: [video_jobs_running, video_jobs_waiting]
```

- **`inputs`** is required with `api: videos` and must be a non-empty list of distinct names from the closed set `text`, `image`, `audio`, `video`. It is stored in that canonical order so the manifest digest names the set, not its spelling. Unknown names, duplicates, or an empty list are refused `custom_manifest_invalid`. `field_types` remains exclusive to `api: extractions` and is refused on `api: videos`.
- **`health`** is required with `api: videos` (omitting it is `custom_manifest_invalid`).
- **`max_concurrent_jobs`** is optional on `api: videos` (refused on other APIs with `custom_manifest_invalid`), defaulting to `1` and bounded to a small positive integer (1 to 16). One video render typically saturates GPU compute and peak memory; extra jobs wait in CapyCTL's queue rather than overloading the engine.
- **Offline multi-component model directory.** CapyCTL continues to pin `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` and supply one `{model_dir}` (ADR 0031 §2). Video models that combine a backbone, refiner, VAE, and text or audio encoders must assemble those artifacts into one complete local `{model_dir}` beforehand; CapyCTL never permits implicit engine downloads.
- **Downgrade.** Because `custom-engines.yaml` is read strictly (ADR 0031 A1), downgrading to a release before 0.4.0 requires removing any `api: videos` custom engine profiles with `capyctl engine remove` first.

### 3. Public inference surface (`/v1/videos`)

The router and standalone endpoint serve four video routes behind the existing inference authentication boundary and named inference keys (ADR 0050), sharing model lookup, queue fairness, and `X-Request-Id` / trace-context propagation (ADR 0037):

| Route | Behavior |
|---|---|
| `POST /v1/videos` | Validates input against the deployment's frozen profile, reserves artifact staging capacity (§6), enqueues or activates the deployment, dispatches the job to an instance, and returns `202 Accepted` with a durable CapyCTL job record. |
| `GET /v1/videos/{id}` | Returns `200 OK` with the durable job status (`queued`, `in_progress`, `completed`, `failed`, `cancelled`, `expired`), progress (`0`–`100` or `null`), error object (when `failed`), artifact metadata (`content_type`, `bytes`, `sha256`, `expires_at` when `completed`), and callback delivery state (when `callback_url` was set). Never wakes a stopped deployment. |
| `GET /v1/videos/{id}/content` | Streams the staged `video/mp4` binary from CapyCTL's private artifact store (`Content-Type: video/mp4`, `Content-Length`, optional HTTP `Range`) once `completed`. Never wakes a stopped deployment. Returns `409 video_not_ready` while `queued` or `in_progress`, `410 video_expired` after expiry or deletion, and `404 video_not_found` for unknown or unauthorized IDs. |
| `DELETE /v1/videos/{id}` | Cancels a `queued` job immediately without launching an engine; cancels an `in_progress` job (§5); deletes the staged artifact and frees disk quota for a `completed` job. Returns `200 OK` with the updated job state. |

`GET /v1/models` advertises `capyctl.api: "videos"` and `capyctl.inputs` in canonical order without waking stopped deployments. Sending a video deployment to `/v1/chat/completions`, `/v1/embeddings`, or `/v1/systemone`—or sending a non-video deployment to `/v1/videos`—returns HTTP `400 api_mismatch` before activation.

**Request formats and input gating.** `POST /v1/videos` accepts both `application/json` and `multipart/form-data`, bounded by the effective upload limit (the negotiated `max_buffered_bytes_total` or a dedicated `video_uploads.max_request_bytes` ceiling, default 64 MiB, hard ceiling 512 MiB; larger payloads fail with HTTP `413 request_too_large` before activation). CapyCTL validates top-level shape and checks declared input kinds before waiting or activating:

- `model` (required non-empty string).
- Text input (`prompt` or structured prompt timeline) requires `text` in the frozen profile's `inputs`.
- Image inputs (`frame_images`, `input_reference` / `input_references` with image MIME type, or `image_reference`) require `image`.
- Audio inputs (`audio_reference` or multipart audio part) require `audio`.
- Video inputs (`video_reference` or multipart video part) require `video`.
- Any supplied kind absent from the profile's declared `inputs` is refused with HTTP `400 input_unsupported`, naming the kind, before activation.
- Common normalized fields (`prompt`, `seconds` / `duration`, `size` / `resolution` / `aspect_ratio`, `seed`, `generate_audio`, `provider_options`) are forwarded intact with `model` rewritten to `{served_name}`; engine-specific validation failures return as `engine_rejected` (HTTP 400/413/422).
- Optional `callback_url` is validated and stripped by CapyCTL before forwarding to the engine (§7); the engine never sees or dials the caller's callback URL.

**Key isolation.** When inference authentication is enabled (ADR 0050), every video job records the owning inference key ID (or administrator identity). `GET /v1/videos/{id}`, `GET /v1/videos/{id}/content`, and `DELETE /v1/videos/{id}` succeed only for the owning key or an administrator; another inference key receives `404 video_not_found` so job IDs are never discoverable across keys.

### 4. Readiness and engine loopback contract

A video deployment cannot use a synthetic render as a startup canary: rendering even a short clip takes tens of seconds to minutes. Instead, readiness for `api: videos` is, in order:

1. The engine's leased loopback port (`127.0.0.1:{port}`) accepts a TCP connection.
2. The manifest's required `health` path answers HTTP `200` on loopback (with `Authorization: Bearer <key>` when `{api_key}` is used), certifying that the engine has finished loading its weights and is ready to accept jobs.
3. The host loopback listener check passes (ADR 0031 §7); any owned process listening off `127.0.0.1` / `::1` stops the launch and fails it `custom_listener_exposed`.

`/health` passing is readiness of the engine process, not proof of output quality; status and docs state that clearly. Wake after a restart follows the same check (video custom engines are `restart_only`, so every wake is a fresh launch).

The custom engine serves the matching loopback contract on `127.0.0.1:{port}`:

- `POST /v1/videos` → accepts the forwarded request (with `model` set to `{served_name}`) and returns `202` or `200` with `{id, status}` (`queued` or `in_progress`).
- `GET /v1/videos/{engine_job_id}` → returns `{id, status, progress?, error?}`.
- `GET /v1/videos/{engine_job_id}/content` → streams the rendered `video/mp4` bytes once `status == "completed"`.
- `DELETE /v1/videos/{engine_job_id}` → requests cancellation or deletes the engine's temporary output.

CapyCTL generates its own opaque public `job_id` (`vid_...`), persists the mapping `(job_id -> deployment_id, instance_id, generation, engine_job_id)`, and never exposes engine-internal job IDs, loopback ports, or filesystem paths to clients.

### 5. Durable job-scoped leases, timeouts, and cancellation

Unlike synchronous inference calls, `POST /v1/videos` finishes its HTTP response while the GPU is still busy. CapyCTL therefore introduces a **durable video job lease** in the SQLite store:

- **Queueing and dispatch.** Submitting `POST /v1/videos` creates a durable job row (`status = queued`) and schedules deployment activation if needed. If the deployment is already busy at `max_concurrent_jobs`, the job waits in CapyCTL's durable queue up to `timeouts.video_queue` (default `10m`, configurable per deployment within host/server bounds).
- **Active lease.** Once an instance is ready and has a free job slot, CapyCTL atomically binds a job lease to `(instance_id, generation)`, dispatches `POST /v1/videos` to the engine (through host ingress when remote), records `engine_job_id`, and transitions the job to `in_progress`.
- **Eviction and idle-stop protection.** While any job lease is held on an instance, idle-stop timers do not fire and scheduler eviction MUST NOT select that instance as a victim (SPEC §10).
- **Progress polling and job timeout.** The controller polls `GET /v1/videos/{engine_job_id}` on a bounded interval (2 s initially, backing off to 5 s) while `in_progress`. Each job has an explicit execution bound `timeouts.video_job` (default `30m`, host/server ceiling default `4h`; separate from chat request deadlines). Exceeding `timeouts.video_job` triggers cancellation and marks the job `failed` with code `video_job_timeout`.
- **Cancellation and uncertainty.** On `DELETE /v1/videos/{id}` or `video_job_timeout` while `in_progress`, CapyCTL sends `DELETE /v1/videos/{engine_job_id}` and marks the lease `cancelling`. Settlement follows ADR 0031 §6:
  - If the manifest declares an `idle` signal and the engine reports idle after the cancellation, the lease settles and the instance stays reusable.
  - Without an `idle` signal (or if the engine remains busy past the cancel grace window), the lease stays `cancelling` until verified exit of the instance's process group at the next stop or restart. Memory accounting is never released before verified cleanup.
- **Engine crash or role restart.** If the instance dies while a job is `in_progress`, the job fails closed (`status = failed`, never silently replayed). After a server or standalone restart, reconciliation checks every persisted `in_progress` job against its retained instance: if the instance is still owned and knows `engine_job_id`, polling resumes; otherwise the job transitions to `failed` and follows ordinary cleanup verification.

### 6. CapyCTL-owned bounded artifact staging store and immediate GPU release

Completed video files are owned by CapyCTL, not left resident inside the video engine:

1. **Handoff on completion.** When polling sees `status == "completed"`, CapyCTL streams `GET /v1/videos/{engine_job_id}/content` from the engine (through host ingress on enrolled hosts) directly into a private temporary file under `<state_dir>/video_artifacts/` (`0700` directory, `0600` files, no-follow creation, matching SPEC §13.3).
2. **Verification and atomic publish.** CapyCTL enforces `video_artifacts.max_artifact_bytes` while streaming, computes the SHA-256 digest and byte length, fsyncs and atomically renames the file to its durable artifact path, and updates the SQLite job row to `completed` with `expires_at = now + ttl`.
3. **Immediate GPU lease release.** Immediately after the durable commit succeeds, CapyCTL sends a best-effort `DELETE /v1/videos/{engine_job_id}` to the engine to discard its copy and **releases the GPU job lease**. The video instance immediately becomes idle and eligible for idle-stop or eviction so LLM, embedding, decision, or extraction deployments can reclaim the GPU without waiting for the client to download the MP4.
4. **Bounded disk quotas and admission.**
   - `video_artifacts.ttl`: default `1h` (minimum `1m`, maximum `24h`).
   - `video_artifacts.max_artifact_bytes`: default `512 MiB` (hard ceiling `2 GiB`).
   - `video_artifacts.max_total_bytes`: default `4 GiB` (bounded aggregate quota, tracked in SQLite and checked against observed filesystem headroom, mirroring ADR 0044's bounded staging discipline).
   - Before admitting a new `POST /v1/videos`, CapyCTL sweeps expired artifacts and checks that reserved + stored bytes plus one `max_artifact_bytes` reservation fit within `max_total_bytes` and available disk headroom; otherwise it refuses immediately with HTTP `507 video_storage_full` before activating any GPU instance. Once the actual artifact size is known, the reservation shrinks to the exact stored bytes (or releases on failure/cancellation).
   - Unexpired completed artifacts are never silently evicted ahead of `expires_at`. A background sweeper and startup reconciliation unlink expired files and orphan temp files and transition expired rows to `status = expired`.

### 7. Outbound completion webhooks (`callback_url`)

Because `callback_url` instructs the server or standalone role to open an outbound network connection to a caller-supplied URL, it is governed by strict default-closed egress rules (SPEC §13.3):

- **Disabled by default.** `video_callbacks.enabled` defaults to `false`. Submitting `callback_url` while disabled returns HTTP `400 video_callback_disabled` before activation.
- **Explicit allowlist when enabled.** Operators who enable callbacks MUST configure `video_callbacks.allowed_hosts` (explicit hostnames, wildcard subdomains, or CIDR ranges). Any URL whose host is not matched is refused at submission with HTTP `400 video_callback_disallowed`.
- **Transport and SSRF protection.**
  - `https://` is required by default; plain `http://` is refused unless `video_callbacks.allow_http_loopback: true` and the target resolves strictly to loopback (`127.0.0.1` / `::1`).
  - Private, loopback, link-local, cloud-metadata (`169.254.169.254`), multicast, and unspecified IP ranges are denied even after DNS resolution unless explicitly matched by a CIDR entry in `video_callbacks.allowed_hosts`.
  - CapyCTL resolves DNS once, validates every resolved address against the policy, dials the validated IP directly with SNI/Host preserved, and **never follows HTTP redirects** (preventing DNS rebinding and redirect-to-internal SSRF).
  - Userinfo (`user:pass@host`) and non-standard schemes are refused `video_callback_disallowed`.
- **Payload and signing.** The callback sends an HTTP `POST` with a small status-only JSON body (`event`, `job_id`, `model`, `status`, `created_at`, `completed_at`, `expires_at`, `error`) — never raw video bytes, prompts, or inference keys. If `video_callbacks.signing_secret_file` (private `0600` file) is configured, CapyCTL attaches `X-Capyctl-Timestamp` and `X-Capyctl-Signature: sha256=<hex>` (HMAC-SHA256 over `<timestamp>.<body>`).
- **Decoupled from GPU custody.** Delivery runs asynchronously *after* the artifact is durably staged and the GPU job lease is released, with bounded concurrency (default 4), strict connect/response timeouts (`video_callbacks.timeout`, default `10s`), response-body truncation/discard, and bounded retries (`video_callbacks.max_attempts`, default `3`, exponential backoff). Callback delivery failure never fails the completed video job and never blocks GPU reclamation; `GET /v1/videos/{id}` exposes `callback: {status: "pending"|"delivered"|"failed", attempts, last_status_code}` without echoing credentials.

### 8. Refusal codes and observability

| Where | Code | HTTP / Exit | When |
|---|---|---|---|
| `engine add` | `custom_manifest_invalid` | exit 27 | Missing `inputs` or `health` on `api: videos`, invalid `inputs` name/duplicate/empty, `field_types` present, or invalid `max_concurrent_jobs`. |
| resolution | `capability_missing:videos` | exit 5 | `api: videos` selected on a built-in native engine or non-video custom profile. |
| resolution | `capability_missing:deep_park` | exit 5 | `residency: deep` or `host_backed` on a video deployment. |
| resolution | `group_shape_unsupported:custom` | exit 5 | `topology` declared on a video deployment. |
| placement | `host_capability_missing:videos_v1` | exit 5 | Target host lacks `videos_v1`. |
| request | `api_mismatch` | HTTP 400 | Video model called on chat/embeddings/systemone, or non-video model called on `/v1/videos`. |
| request | `input_unsupported` | HTTP 400 | Request includes an input kind (`text`, `image`, `audio`, `video`) not declared in the profile's `inputs`. |
| request | `video_callback_disabled` | HTTP 400 | `callback_url` supplied while `video_callbacks.enabled` is `false`. |
| request | `video_callback_disallowed` | HTTP 400 | `callback_url` violates scheme, allowlist, or private-IP egress policy. |
| request | `request_too_large` | HTTP 413 | Upload body exceeds effective request byte bound. |
| request | `video_storage_full` | HTTP 507 | Artifact staging store cannot reserve `max_artifact_bytes` within quota/headroom. |
| job / fetch | `video_not_found` | HTTP 404 | Unknown job ID, or job owned by a different inference key. |
| fetch | `video_not_ready` | HTTP 409 | `GET /v1/videos/{id}/content` called before `status == completed`. |
| fetch | `video_expired` | HTTP 410 | Artifact TTL expired or deleted via `DELETE /v1/videos/{id}`. |
| execution | `video_job_timeout` | job `failed` | Render exceeded `timeouts.video_job`. |
| launch | `custom_listener_exposed` | launch failed | Owned engine process listens off loopback (ADR 0031 §7). |

Metrics and management status report per-deployment video job counts (`queued`, `in_progress`, `cancelling`), render durations, staged artifact count/bytes against quota, and callback delivery outcomes. Prompts, uploaded media, and rendered video bytes are never written to logs or management snapshots (matching `docs/operations/data-retention.md` and SPEC §13.3).

### 9. Acceptance matrix and qualification before any claim

Implementation adds acceptance tests **T76–T79** to `SPEC.md` §20:

- **T76 (Video lifecycle, staging, and GPU release):** Custom `api: videos` deployment submits `POST /v1/videos`, holds a durable job lease through `in_progress` (blocking idle-stop and eviction), stages the completed MP4 into private `0600` storage with SHA-256 verification, immediately releases the GPU lease so a competing deployment can start, serves `GET /v1/videos/{id}/content` while the video engine is stopped, and expires the artifact cleanly at TTL.
- **T77 (Input gating, quotas, and key isolation):** Refuses undeclared input kinds (`input_unsupported`) before activation, refuses oversized uploads (`413`) and exhausted artifact quota (`507`) before activation, isolates job status/content/delete across named inference keys (`404`), and refuses `api: videos` on built-in native engines (`capability_missing:videos`) and older hosts (`host_capability_missing:videos_v1`).
- **T78 (Cancellation, timeout, and crash/restart recovery):** `DELETE` cancels queued jobs without launch, cancels in-progress jobs with ADR 0031 §6 idle-signal or stop-settled lease accounting, enforces `timeouts.video_job`, fails closed on engine exit without silent replay, and reconciles persisted jobs and orphan staging files across role restart.
- **T79 (Webhook egress safety and decoupled delivery):** Refuses `callback_url` when disabled (`video_callback_disabled`) or outside allowlist / resolving to private or metadata IPs / redirecting (`video_callback_disallowed`), verifies HMAC signature and status-only payload when allowed, and proves slow or failing callbacks do not hold the GPU lease or fail completed jobs.

**CPU and Fake-engine tests are not qualification.** Before claiming video generation qualified in 0.4.0, live hardware checks must run on unified-memory (GB10) and discrete-GPU hosts with a real video runtime (such as a single-GPU Vidu S3 Mini custom engine or qualified diffusion server) covering submit, poll, artifact handoff, immediate GPU reclamation by a chat model, `/content` download after video-engine stop, TTL cleanup, cancellation, and allowlisted webhook delivery.

## Later, not in 0.4.0

- Built-in native adapters for SGLang Diffusion and vLLM-Omni (flag rendering, checkpoint sizing, and native qualification).
- Multi-GPU custom engine topologies (required for multi-GPU video models such as TP4 MoE backbones).
- Real-time bidirectional streaming video protocols (WebSockets / WebRTC) and video remix/extend sub-endpoints.
- External object storage (S3-compatible) for completed video artifacts beyond local bounded staging.

## Owner decisions, 2026-12-09

1. **Custom engines first (`api: videos` on ADR 0031), scheduled for 0.4.0:** follow ADR 0041's pattern; native SGLang Diffusion and vLLM-Omni paths remain gated (`capability_missing:videos`) until separately qualified.
2. **CapyCTL-owned bounded artifact staging store with immediate GPU release:** stage completed MP4s in a private disk cache with TTL and byte quota, then release the GPU job lease immediately so LLM deployments can reclaim the GPU while clients fetch `/content` later.
3. **Async `/v1/videos` plus outbound completion callbacks (`callback_url`) in 0.4.0:** include JSON and multipart uploads on `POST /v1/videos`, `GET /v1/videos/{id}`, `GET /v1/videos/{id}/content`, `DELETE /v1/videos/{id}`, and opt-in SSRF-hardened `callback_url` webhooks; exclude real-time WebSocket streaming from 0.4.0.
4. **Design and scheduling only in this change:** record ADR 0053, its change file, and the 0.4.0 item in `AGENTS.md` on a dedicated branch off `main` before implementation begins.
