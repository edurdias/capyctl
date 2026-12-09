# CapyCTL 0.3.0

CapyCTL 0.3.0 adds confirmed engine installation jobs, local desktop
permissions, named inference keys, agent harness setup commands (`capyctl pi`,
`capyctl omp`, `capyctl opencode`), vLLM 0.35.0 / LMCache 0.6.x / SGLang 1.0.0
launch compatibility audits, unconditional offline model-loading switches and
pre-launch source completeness checks for vLLM and SGLang, broader Linux glibc
2.35 compatibility, and removes the built-in TensorRT-LLM launch path.

## Remarks for people upgrading to 0.3.0

- **Back up stopped role state before upgrading.** 0.3.0 advances the store
  schema from stamp 66 (0.2.0–0.2.3) to **stamp 70** (`capyctl preflight
  --state-dir DIRECTORY --role standalone --json` reports `binary.store_max: 70`).
  Once opened by 0.3.0, a store cannot be reopened by any 0.2.x binary; rollback
  requires the pre-upgrade backup.
- **TensorRT-LLM is removed.** Saved TensorRT-LLM deployments remain readable
  and removable so existing stores keep opening, but starting, switching to, or
  activating a retired TensorRT-LLM revision is refused with
  `engine_unavailable_in_release:tensorrt_llm` (CLI exit 5).
- **Engine installation trust and resource boundaries.** Nothing downloads or
  runs until you confirm the preview digest. Standard mode runs upstream build
  and install code as your user with network and filesystem access and is not a
  sandbox; strict mode requires lockfiles and Linux confinement and refuses
  instead of falling back. Compilation has a wall-clock deadline of at most one
  hour; memory caps require delegated cgroup-v2 controls (otherwise parallelism
  is capped at two jobs and builds can exhaust host memory). A model start is
  not held back by a running installation job on a small machine.
- **What was verified live before this release.** On 2026-12-09, `0.3.0-dev`
  (`4161b196`) and the installed `v0.3.0-rc.1` (`c9e1e9e2`) release binary
  (differing from 0.3.0 only in version string, `sglang-100-audit.md` folding,
  and these notes) ran live on one x86-64 discrete-GPU laptop (NVIDIA GeForce
  RTX 4090 Laptop GPU, 16 GiB VRAM) against real engines with isolated state and
  model files, plus strict packaging verification on both `x86_64` and `aarch64`
  (GB10):
  - **Engine installation (Stage D):** previewed under delegated cgroup-v2
    limits (`memory_enforcement: cgroup_v2`), confirmed and installed
    `vllm==0.35.0` (201 packages, 98,756 manifest entries, 14.3 GB), verified
    the completion receipt via `capyctl engine add`, deployed and served an
    authenticated chat completion (`qwen3-4b-installed`, 18.4 ms TTFT, 64.6
    tok/s), removed the profile, previewed uninstall (112,880 entries, 14.0 GB),
    and confirmed receipt-owned removal (`disk_bytes: 0`, directory deleted).
  - **Delegated cgroup-v2 and strict confinement enforcement tests:** all three
    ignored Linux kernel enforcement tests (`delegated_scope_has_enforced_limits_when_available`,
    `cgroup_oom_stops_only_the_install_worker`, and `strict_scope_denies_network_and_outside_writes`)
    passed on this host inside a delegated user cgroup-v2 scope.
  - **Desktop permissions:** authorized an `--scope operate` grant, parked a
    running `vllm 0.35.0` deployment (`qwen3-4b-vllm`; GPU memory dropped from
    12,289 MiB to 603 MiB), woke it via the grant (restored to 12,217 MiB),
    verified authenticated chat after wake (30.8 ms TTFT, 62.7 tok/s), revoked
    the grant, and verified `desktop status` exited 3 (`unauthenticated`).
  - **Pi (`pi 0.84.4`) and omp (`omp/19.4.5`) harnesses:** both passed
    `scripts/live/harness/check.py` end-to-end against real `vllm 0.35.0`
    (`qwen3-4b-vllm`, 16,384 context), including key creation, challenge nonce
    verification, router-selection log match, key revocation (HTTP 401), and
    byte-exact settings restoration (`omp` verified on the installed
    `v0.3.0-rc.1` release binary).
  - **Offline model loading (`#371`):** both `vllm 0.35.0` and `sglang 0.5.22`
    refused an incomplete local model directory (missing tokenizer) before
    launching any engine with `source_incomplete:tokenizer`, and both started
    Ready and served authenticated chat inside `bwrap --unshare-net` with
    outbound IP and DNS denied (`ENETUNREACH` / `EAI_AGAIN`; `vllm 0.35.0` 21.0
    ms TTFT / 64.6 tok/s; `sglang 0.5.22` 54.2 tok/s on installed `v0.3.0-rc.1`).
  - **Discrete-GPU idle start (`#447`) and release install (`install.sh`):**
    installed `v0.3.0-rc.1` from its archive via `install.sh`, confirmed idle
    discrete-GPU start without pre-waking `nvidia-smi`, and ran strict packaging
    verification (`CAPYCTL_VERIFY_STRICT=1 scripts/verify-packaging.sh`, 120/120
    installer checks, `glibc 2.34` floor) on both `x86_64` and `aarch64` (GB10).
  - **OpenCode (`opencode 1.19.6`) harness, on the 0.3.0 release binary:** on
    2026-12-09 the `aarch64` 0.3.0 archive (`75da757c`) was installed with
    `install.sh` on one GB10 unified-memory host, where it started a registered
    llama.cpp `0.7.0+620d222` build with Qwen3-4B Q4_K_M (GGUF) at 40,960
    tokens of context and served an authenticated chat completion. `capyctl
    opencode` then passed `scripts/live/harness/check.py` end-to-end there: key
    creation, the exact challenge nonce returned through OpenCode (7,254 input
    tokens, finish reason `stop`), router-selection log match, key revocation
    (HTTP 401) and byte-exact restoration of `opencode.json`. This is one
    prompt on one engine and one model; it is the only live check run on a
    binary built from the release commit.
- **What is NOT yet verified live (and must not be treated as qualified).**
  CPU and Fake-engine tests are not native engine qualification:
  - **`capyctl opencode` at small context windows:** with `opencode 1.18.33`,
    whose default prompt measured about 15,100 tokens, OpenCode entered its
    auto-compaction loop on deployments with 16,384 and 24,576 tokens of
    context (`limit.output = floor(context/2)`). Small windows were not
    retried with `opencode 1.19.6`. A tool-call round trip and a parked-model
    wake through OpenCode were not checked either.
  - **Further engine-installer qualification rows:** cold source/JIT builds,
    reconnect, cancellation, upgrade/rollback, and non-x86-64 installs remain
    owed.
  - **New engine versions:** vLLM 0.35.0, LMCache 0.6.0rc1 (`LC13–LC18`), and
    SGLang 1.0.0 remain `CUSTOM yes` pending their full live qualification
    checklists.
- **What to report.** File issues with `capyctl version --json`, host OS and
  glibc version, GPU model, and redacted command/log output.

## Engines

- **Prepare engines through confirmed durable jobs.** Preview with `engine install --file`, confirm its digest, inspect or cancel the operation, list receipts with `engine installs`, and preview removal with `engine uninstall`. Authenticated management resources use the same semantics. Standard mode is explicitly not a sandbox; strict mode requires additional confinement. Successful installation prints a separate registration command and grants no approvals.
- **Declare pinned source submodules and binary-only dependency policy.** Nested source commits and installer policy are closed inputs, not recipe script hooks. Source fetches require Git 2.37 or newer from host tool directories checked to be root- or current-UID-owned and not group- or other-writable, not downloaded tool payloads. The confirmed installation checks Git before network contact or staging; read-only preview remains non-executing.
- **Keep the operation ID after a lost response.** Inspect or cancel that same job rather than previewing another build. A completed installation is still unregistered, unapproved and unqualified. Registration uses the role's state-directory engine files. Existing engines and approvals are not changed; upgrades need a separate installation and registration.
- **Status before confirmation closes that preview.** Inspecting or cancelling an operation that has never started durably abandons it. Request a new preview and confirmation if installation is still intended.
- **Delegated cgroup-v2 scope discovery, cleanup, and strict root confinement.** Engine-installation resource scopes now work under systemd `Delegate=yes` + `DelegateSubgroup=...` leaf subgroups, remove empty cgroups cleanly on Linux `cgroupfs`, and remount the strict `bwrap` root filesystem read-only.
- **Accept gzip-compressed `.tar.gz` archives in strict and native-archive installs.** Locked interpreter/tool payloads and `native_archive` artifacts now accept gzip-compressed POSIX tar archives with regular-file/directory restrictions, expansion limits, trailer verification, and a 64:1 decompression-ratio cap.
- **vLLM 0.35.0 launch compatibility and policy audit.** CapyCTL now launches vLLM 0.35.0 after upstream removed `--log-config-file`, explicitly disables `--enable-scale-out` when parking launches set `VLLM_SERVER_DEV_MODE=1`, requires the admin key on `/inference/v1/abort_requests`, reserves `--tokens-only`, `--mm-tensor-refs-config` and `--mm-shm-cache-buffer-name`, gates `--ec-events-config` behind explicit host approval, and recognizes 0.35.0's updated sleep-preservation chain.
- **LMCache 0.6.x (including 0.6.0rc1) support for vLLM 0.34.0 and 0.35.0.** CapyCTL now accepts LMCache 0.6.x releases (including `0.6.0rc1`, which lifts the upstream `opentelemetry-api <= 1.40.0` cap that blocked vLLM 0.34.0 and 0.35.0) alongside 0.5.6+ on the 0.5.x line, retaining all launch-time `cache_salt`, transfer-mode, and sleep-preservation shape checks. Live qualification (LC13–LC18) remains pending before adding certified parking rows.
- **SGLang 1.0.0 launch compatibility and policy audit.** CapyCTL now launches
  and observes SGLang 1.0.0 after upstream removed `--tool-call-parser qwen25`
  (switching Qwen3/Qwen3.5 auto-selection to `qwen`, supported from 0.5.20
  onward) and `enable_dp_attention` (checking `attn_dp_size == 1` in park
  observation), pins `allow_local_media_files=False` and `kda_dwdp_size=None`,
  owns `SGLANG_ADMIN_API_KEY`, gates `--allowed-media-domains`,
  `--engram-config` and `--moe-ascend-ops-config` behind explicit host
  approval, and verifies SGLang 1.0.0's LMCache sleep-preservation shape.
  SGLang 1.0.0 remains `CUSTOM yes` pending live qualification.

## Controller

- **Desktop status and controls without sharing the admin token.** A local read grant shows cached status and follows changes. Operate also starts, parks and stops existing deployments; manage also deletes them. Grants use private files or inherited descriptors and can be revoked independently. A stolen manage grant can stop and delete every deployment. Revocation stops further access; saved deployment files allow redeployment. Model files, engine installations and logs remain. Pending cleanup is not deletion.
- Each desktop grant can submit 64 action requests and attempt eight event stream connections per rolling minute. Clients that receive `429 queue_full` should wait for `Retry-After` before trying again.
- Scripts now receive exit 3 for `unauthenticated` and exit 2 for `deployment_already_running`. Neither sets a deployment's last problem.

## Requests

- **Give clients separate inference keys.** Create, list and revoke up to 16 named keys with `capyctl inference keys` or the web UI. The existing key keeps working as `default`. Revocation stops new requests, not requests already accepted. Back up role state before upgrading.

## CLI

- **Configure Pi, omp, or OpenCode.** `capyctl pi`, `capyctl omp`, and `capyctl opencode` write a `capyctl` provider for the role's visible chat routes with a separate named inference key (never printed or written inline). Preview with `--dry-run`, inspect with `--status`, update with `--refresh`, or undo with `--remove`. See the remarks above for live qualification status per harness.
- **Development and prerelease builds identify themselves.** `capyctl version` now reports `"prerelease": true` in JSON and adds a `build: prerelease (not a published release)` line in text output on development and release-candidate builds.

## Memory

- **Checkpoint sizing for vLLM and SGLang.** Non-indexed `.safetensors` files proven to contain only tensors already listed in `model.safetensors.index.json` are excluded from loader weight sizing (unless a `consolidated*.safetensors` file, draft model, or weight-affecting engine option is present), while full checkpoint digests and disk accounting remain unchanged. Excluded files are shown in deployment status.

## Changes

- **TensorRT-LLM removed as a built-in engine.** Standalone and server can open a store with saved TensorRT-LLM deployments and run other deployments. Starting, switching to or activating a retired revision reports `engine_unavailable_in_release:tensorrt_llm` (CLI exit 5). Use the registered profile name in the diagnostic to remove it, or edit the host document if the profile was declared there. If the revision predates saved profile names, `capyctl engine list` identifies the registered profiles. Select a supported profile before starting the deployment again.

## Fixes

- **Broader Linux glibc compatibility.** Both x86-64 and ARM64 release binaries are now built on Ubuntu 22.04 for glibc 2.35 or newer, so Ubuntu 22.04 and Debian 12 run them without a loader error or weak-version warning.
- **vLLM and SGLang always start in offline model-loading mode.** `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` are now set on every launch (including SGLang) instead of following the role's environment. The local source must already hold every file the model needs; the setting is not a network sandbox.
- **A vLLM or SGLang model whose files are incomplete is refused before it starts.** If the model's directory on the host has no config file or no tokenizer file (often a `model.source.huggingface.files` list that leaves one out), the start is refused at once with `source_incomplete:config` or `source_incomplete:tokenizer` (`source_incomplete:draft_config` for a draft model), and `capyctl start` and `capyctl status deployment` say what to add. Add the file, deploy the model again and start it. See [what the source must hold](../operations/configuration.md#what-a-vllm-or-sglang-source-must-hold).
- **Discrete-GPU standalone starts no longer fail with stale observations after idle.** When a discrete laptop GPU wakes from runtime power management, standalone live admission now samples the GPU before host memory so a slow GPU wake does not age the host memory reading past the 2 s freshness window.
- **`capyctl omp` now pins `compat.thinkingFormat: "openai"`.** Prevents `omp` from emitting non-OpenAI top-level `preserve_thinking` fields for Qwen-named local models, which CapyCTL's chat endpoint refuses.
- **Hardware-shape migration reconciles exited engine installations.** If a standalone machine restarts or reboots with a changed GPU/memory layout after an interrupted engine installation, CapyCTL now verifies whether that installation worker has exited and settles proven-exited charges before migrating the generated resource policy, while still refusing to replace the policy if an installation worker is running or unverifiable.
- **Engine installation distinguishes changed inputs from a busy host.** Confirming changed files returns `confirmation_stale` (exit 2) without starting or charging a build. If the confirmed build does not fit, the CLI identifies the resource and shows requested and available bytes (exit 4).
- **Large engine installations can be removed and interrupted removals resumed.** Uninstall previews report the entry count, bytes, top-level directories, and the location and checksum of the full host inventory. Previewing the same installation again and confirming the new digest resumes an interrupted removal. CapyCTL refuses to remove a replacement directory or cross into a mounted filesystem.
- **A busy installation lock no longer looks like an active deployment.** If another operation holds the lock, CapyCTL reports `installation_busy`. Uninstall reports `operation_not_found` for a preview cancelled before installation.
- **Recovering an interrupted engine installation handles simultaneous worker exit and reaped children.** Recovery decides from remaining processes without failing with `process_ownership_unknown`, and a host that reaps orphaned processes no longer interrupts an installation by taking a build command's exit status.
- **Implicit vLLM context sizing respects the usable KV-cache boundary.** When a vLLM deployment leaves `engine_config.context_length` unset, CapyCTL reserves four KV blocks (instead of one) for vLLM's null block and usable-allocation rounding so the derived `--max-model-len` fits within what vLLM 0.34.0+ can allocate at startup (for example, 29,056 tokens instead of 29,104 for Qwen3-4B with a 4 GiB KV cache).
- **Standalone startup ownership conflict.** Starting a second standalone role on a state directory already owned by a running role now reports `controller_owned` (exit 6) with a hint to use the existing role or choose a different state directory, instead of `internal` (exit 13).
- **Oversized llama.cpp embedding inputs now return a client error.** When managed llama.cpp rejects an embedding input that exceeds its physical batch size, CapyCTL returns HTTP 400 `engine_rejected` instead of HTTP 502 `engine_error`, while keeping unrelated engine 500 failures as server errors.
- **Consistent host publication validation.** Host configuration publications with incomplete runtime profiles are refused with the same field error whether or not the publication includes a `resource_policy`.
- **OpenAI `store: false` on chat requests.** `POST /v1/chat/completions` accepts `store: false` (and `store: null`) as a no-op and strips it before forwarding to the engine, while continuing to refuse `store: true` with `400 unsupported_parameter`.
- **Documentation matches the release.** The site opens the latest release's guides. Choose **Next (unreleased)** to read about changes on `main`. Install commands in both editions use the latest published release.
- **Already shipped in 0.2.2 and 0.2.3.** Fixes shipped in [0.2.2](../operations/release-notes-0.2.2.md) (explicit permissions for new private state/model-source files, graceful server WAL close, installer glibc pre-check, late-GPU startup handling, TensorRT-LLM messaging) and [0.2.3](../operations/release-notes-0.2.3.md) (explicitly budgeted discrete-GPU llama.cpp offload checked against combined GPU and host-RAM budgets) are also present here and are not new for upgrades from 0.2.3.

## Documentation

- **Engine policy JSON and safe state directories.** [Engine options](../guide/engine-flags.md#saving-and-comparing-the-json-table) documents the redirected compact JSON form of `capyctl engine flags --format json` as the supported saved-table form for byte comparison, and [Files and state](../operations/configuration.md#files-and-state) and [Run on one machine](../guide/one-machine.md#2-start) cross-link the safe state-directory ancestor rule in [Layout](../operations/install.md#layout).
