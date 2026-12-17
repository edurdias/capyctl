# Keystone — working agreement

Rust controller for managing inference-engine deployments on hardware that cannot
keep all model weights resident. The primary audience is home users and prosumers
running models on GPU machines they own.

Current phase: 0.4.0 is the latest release, cut from `main` and continued on
`release/0.4`. Work on `main` is for 0.5.0 and need not match what a release
binary supports. 0.4.0 shipped asynchronous video generation for custom engines
(`api: videos`, ADR 0053), `model.draft`, capability-probed `cache_salt`
isolation, `ple_file` / lazy-mode disk tables / `--moe-cache-mib` sizing for
llama.cpp, installation job settings in the role document and CLI flags, and
source-built llama.cpp install prefix registration.
0.3.0 shipped engine installation, desktop permissions, named inference keys,
harness set-up (Pi, omp and OpenCode), the vLLM and SGLang offline switches and
pre-launch source check, and the removal of TensorRT-LLM. The kernel build
phase, held start, files-level engine isolation, the admission check and
bundles remain for the next minor.
Live qualification of the core 0.2 features is still incomplete; CPU and
Fake-engine tests are not qualification. TensorRT-LLM was removed for 0.3.0
(owner decision 2026-12-03). Keep its saved profiles readable and removable;
do not reinstate a launch path. Only the owner publishes releases.

This file is the working agreement for every contributor, human or coding agent.

## Authoritative documents

Read these in order when orienting. Lower entries never override higher ones.

1. `docs/SPEC.md` — authoritative product requirements, MUST/MUST NOT, delivery
   gates (§18) and the T01–T58 acceptance matrix (§20).
2. `docs/design/adr/` — architecture decision records. ADR 0012 onward records
   owner decisions made after the F2 design (deep parking default-on, instances and
   placement, engine configuration, per-instance lifecycle, revoked-host recovery,
   version skew, engine registration, and ADR 0019 for discrete GPUs and the network
   inference endpoint, ADR 0021 for terminal output: text by default, JSON on
   request, ADR 0024 for tool-call and reasoning parsers chosen by model family, and
   ADR 0025 for standalone memory limits and TensorFold's memory cap).
3. `docs/design/milestones/f2-sglang-design.md` — approved F2 design.
4. `docs/plans/` — per-slice implementation plans. Feature design notes written
   ahead of their plans live in `docs/specs/`.
5. `docs/runbooks/f2-current-status.md` — **the single status authority.**
   What is done, what remains, what needs owner attention, what is queued next.
   Changes merged since the last release wait in `docs/changes/` and are folded
   into it when a release is cut; read both.

If a summary disagrees with `docs/SPEC.md`, the spec wins.

Operator-facing docs: `docs/operations/install.md` (install, services, upgrades,
discrete GPUs, containers), `docs/operations/configuration.md` (every setting),
`docs/operations/network-access.md` (the inference endpoint on the network) and
`docs/operations/data-retention.md` (what is kept about requests, and for how long).
Live test harness: `scripts/live/matrix/README.md`.

## Documentation rules

These exist because process artifacts once grew to 376 files and 7.4 MB and
became harder to audit than the code they described.

- **One status document.** `docs/runbooks/f2-current-status.md` only. Do not create
  `progress.md`, `continuation-*.md`, or per-slice status narratives.
- **A pull request adds a change file; it does not edit the runbook or the
  release notes.** It records its status entry and its release note (with the
  release notes section it belongs under, or `none`) in one new file,
  `docs/changes/<short-slug>.md`, in the format `docs/changes/README.md`
  gives. Entries at the top of those two files made every merge conflict with
  every open pull request. When a release is cut,
  `scripts/assemble-changes.sh <version>` folds the change files into the
  runbook (top, newest first) and the release's notes (under their sections)
  and removes them (`docs/operations/releasing.md`). Existing runbook entries
  stay where they are; correcting one in place is still an edit to the
  runbook.
- **Never persist regenerable output.** No `review-*.diff` files — a diff is
  `git diff <base>..<head>`. No saved reviewer/agent prompt files. Record the
  commit range, not the bytes.
- **A per-unit report lives only while its unit is uncommitted.** Once the unit
  commits, its evidence belongs in the commit message and its change file;
  move the report to the slice's `archive/` directory.
- **Prose is normal English**, in documents and commit messages, regardless of
  chat style settings.
- **Keep published material neutral.** Never name the downstream platforms,
  services or customers that run Keystone, or their internal identifiers
  (recipe, build or node IDs), in tracked files, test fixtures, commit
  messages, pull request titles and bodies, issues or release notes. Describe
  such a setup by what it is ("another Keystone installation", "a production
  SGLang recipe") and give its flags or numbers.
- Local working notes (per-unit reports, review ledgers) are gitignored, so
  anything written there is unrecoverable once removed. Archive rather than delete.

## Verification

CI "CPU checks" is a fast gate on a 4-core runner. Its steps, in order: fmt
check, `scripts/check-name.sh`, workspace clippy (`cargo clippy --workspace
--all-targets --locked -- -D warnings`), unit tests (`cargo test --workspace
--lib --bins --locked --no-fail-fast`), runtime Python tests with the pinned
`torch_memory_saver` fixture, pinned shellcheck v0.11.0,
`scripts/test-install.sh` and `scripts/test-assemble-changes.sh`. The
integration suites are too heavy for that runner and run locally.

- `scripts/ci-local.sh` (fast) runs exactly the CI steps in order under CI's
  limits (4 cores via `taskset`, 16 GB via `systemd-run --user --scope` when
  available, target dir `target-ci`, fixture archive cached under
  `~/.cache/keystone-ci/`). Run it before every push.
- `scripts/ci-local.sh --deep` adds the authoritative core suite
  (`cargo test -p keystone-adapters -p keystone-store -p keystone-controller
  -p keystone-management -p harness --all-targets --no-fail-fast --locked --
  --test-threads=4`) and then the rest of the workspace (`cargo test
  --workspace --exclude` each of those five packages `--all-targets
  --no-fail-fast --locked`), so every package's tests run once. It is required
  before every merge and in every final review, and its result goes in the PR
  body. Deep steps run without limits in the normal `target` dir; `--ci-shape`
  applies the CI limits to them too. `--only workspace` alone is therefore not
  the whole workspace; run `--only core` as well.
- Other flags: `--list`, `--only <step>`, `--no-limits`.

Installer changes also run `scripts/test-install.sh`; packaging changes run
`scripts/verify-packaging.sh`.

One owned-state test spawns a child process that reports a nested summary; the
distinct test total excludes that duplicate.

A test may signal only a process or process group it started. Before sending
any signal, validate that the PID or group ID is an integer greater than 1 and
still belongs to that test. On a shared workstation, run process fixtures
only in a private PID namespace with its own `/proc`
(`bwrap --unshare-pid --proc /proc`). If that isolation is unavailable there,
skip those fixtures.

**CPU and Fake-engine tests are not qualification.** Passing tests never establish
that a native engine recipe works. Say so explicitly in any status claim.

GitHub Actions runs CPU checks and site checks once the repository is public;
all workflows skip execution while it is private. Local verification remains
required when hosted checks have not run. The manual release workflow builds
and verifies both Linux architectures and uploads artifacts; it never publishes.
See `docs/operations/releasing.md`. Land fixes on `main` by pull request first.
For a patch, backport the fix by pull request to the corresponding release
branch and tag the tested commit on that branch. Never push directly to
`main` or a release branch. Only the owner publishes releases.

## Hard constraints

- Live work is authorized on the two lab hosts, host A and host B, with the
  control-plane server on the control host. Their real names and addresses live
  only in the untracked `scripts/live/matrix/hosts.local.env` (see
  `hosts.example.env`). Owner authorized host B on 2026-09-19.
- Live work is also authorized on the maintainers' local machines, a discrete-GPU
  laptop included. On a local machine: no driver, CUDA or system-package changes,
  and engine virtual environments only in the home directory. The lab-host rules
  above (no new environments beyond the listed exceptions) still apply to the lab
  hosts.
- Measurements require an idle host; the owner's work takes precedence.
- Before stopping a lab host's serving software, tell everyone else using the
  hosts. Stop it only briefly and on only one host at a time. Restore service
  before stopping the other host. Never stop a maintainer's laptop node.
- Never touch anything under ~/keystone-extract* on either host. This standing
  restriction on live qualification work does not revoke the separately approved
  extraction work recorded below.
- A busy host B may run only GPU-less Keystone control roles, never an engine or
  measurements.
- Owner decisions 2026-11-30: host B may be used together with host A for the
  two-host TensorFold rows once host A is free. Serving-node software on host A
  may start by itself, so every live run keeps a guard against GPU processes it
  did not start. A live run isolates its model-source store as well as its state.
- Do not change engine environments, drivers, or reboot hosts. The engine virtual
  environments and historical approvals (list updated 2026-12-04):
  - both hosts: SGLang 0.5.21, SGLang 0.5.22 (approved 2026-10-17, for decision
    models), vLLM 0.30.0, TensorFold 0.6.5 and TensorFold 0.6.6
    (on host B, each TensorFold venv is a byte-identical copy of host A's, made with
    owner approval; 0.6.6 approved 2026-10-14), and a llama.cpp v0.7.0 build in the
    home directory (approved 2026-10-16, for Nemotron 3.5 Bolt and Super VL);
  - host A, for qualifying LMCache (ADR 0033), approved 2026-10-21, made
    2026-10-22: ~/vllm-0.32.0-lmcache-venv (a copy of the vLLM 0.32.0 environment
    with the LMCache 0.5.6 wheel) and ~/sglang-0.5.22-lmcache-venv (a copy of the
    SGLang 0.5.22 environment with LMCache 0.5.6 built against its torch 2.14.1);
    installing LMCache left torch, vLLM and SGLang unchanged and moved numpy,
    protobuf, grpcio, OpenTelemetry and prometheus-client down to its bounds; on
    host B, both are byte-identical copies of host A's, owner approved 2026-10-22;
  - host A: vLLM 0.31.0 and a llama.cpp v0.6.0 build in the home directory
    (approved 2026-10-14), and basal 2.2.0 (~/basal-2.2.0-venv, torch 2.11.0
    cu130), approved 2026-10-20 for qualifying custom engines (ADR 0031), and vLLM
    0.32.0 (~/vllm-0.32.0-venv, approved 2026-10-21, for chat), and a ModelOpt
    0.47.0 environment (~/modelopt-0.47.0-venv: nvidia-modelopt 0.47.0, torch
    2.13.0 cu130, transformers 5.14.1) with a ModelOpt 0.47.0 source checkout
    (~/Model-Optimizer-0.47.0), approved 2026-11-03 for converting checkpoints for
    keystone-recipes (Qwen3.8-27B NVFP4); not an engine; and MiaAI-Lab's exllamav3
    fork (~/exllamav3-mia-venv, commit 63b32f00, torch 2.13.0 cu130) with their
    deployment kit (~/mia-kit, commit 12421873), approved 2026-11-03 for comparing
    their EXL3 Qwen3.8-27B checkpoint as a custom engine (ADR 0031);
  - host A, approved 2026-11-09, made 2026-11-10: vLLM 0.33.0 (~/vllm-0.33.0-venv,
    torch 2.14.0+cu130), for qualifying it (#239) and the DFlash prefix-cache fix, to
    be copied byte-identical to host B once qualified; and llama.cpp b12242 (commit
    3b4d6ab3, CUDA architecture 121a, ~/llamacpp-b12242), for comparing PrismML's
    Ternary Bonsai 2 27B (Hadamard-rotated ternary GGUF) with the NVFP4 builds;
  - host A only, for qualifying TensorFold's native line (ADR 0039): TensorFold
    1.0.0 at ~/tensorfold-1.0.0 (the release archive as installed, owner decision
    2026-10-25) and TensorFold 1.1.5 at ~/tensorfold-1.1.5 (the release archive,
    unpacked with its checksum file checked, owner decision 2026-10-27);
  - host A, approved 2026-11-10 for the measured 0.2.0 catalog: SGLang 0.5.23
    (~/sglang-0.5.23-venv, torch 2.14.1+cu130), TensorFold native 1.2.6
    (~/tensorfold-1.2.6, checksum-verified aarch64 release), llama.cpp v0.9.0
    (~/llamacpp-v0.9.0, commit cd959bae99ff4bed22bef2604f45241c09bbb8c8,
    CUDA architecture 121a-real), and LMCache 0.5.7 source builds in separate
    copies of the latest engine environments (~/vllm-0.33.0-lmcache057-venv,
    torch 2.14.0+cu130; ~/sglang-0.5.23-lmcache057-venv, torch 2.14.1+cu130,
    both TORCH_CUDA_ARCH_LIST=12.1). Existing environments remain read-only;
    the new approved installations stay after session cleanup;
  - historical only: the 2026-11-10 host A catalog also approved TensorRT-LLM
    1.4.0rc3 (~/tensorrt-llm-1.4.0rc3-venv, aarch64 NVIDIA wheel,
    torch 2.14.0+cu132, pip Open MPI 4.1.8
    and mpi4py). TensorRT-LLM is held out of 0.2.0 (owner decision
    2026-11-11, confirmed 2026-11-30); this is not a current environment
    approval and nothing is to be installed for it;
  - host A, approved 2026-11-11 for LMCache through sleep on unified memory
    (LC13U–LC16U, ADR 0034 owner decision 2026-11-11): vLLM 0.34.0rc1 with
    LMCache 0.5.7 source-built against its own torch
    (~/vllm-0.34.0rc1-lmcache057-venv, TORCH_CUDA_ARCH_LIST=12.1), made the
    same way as the 0.33.0 copy above and kept after session cleanup. Only this
    test tuple has the bounded dependency exception of 2026-11-12 below;
  - host A, approved 2026-11-13 for the 0.2.0 tracing, EM6 and #235 rows,
    in the home directory and kept after the session: SGLang 0.5.23 with
    OpenTelemetry API, SDK and OTLP exporter 1.39.1; SDK-free SGLang 0.5.23;
    observational vLLM 0.33.0 with the EM6 header-name recorder hook; editable
    SGLang 0.5.23 for #235; and, only if ~/vllm-0.33.0-venv lacks the OTLP
    exporter, a tracing copy of vLLM 0.33.0. The approved recipe was the
    aarch64 form of the old live branch's `scripts/live/v020/setup.sh`;
    each environment retains its freeze and fingerprint;
  - host A, approved 2026-12-01, made 2026-12-01, for 0.2.0 qualification:
    llama.cpp v1.1.0 (~/llamacpp-v1.1.0, commit 171527522610996f5f0acf12334e185156ca8f44,
    CUDA architecture 121a-real); vLLM 0.34.0 (~/vllm-0.34.0-venv,
    Python 3.12.14, torch 2.14.0+cu130, official aarch64 wheels, without
    LMCache); TensorFold 1.3.7 (~/tensorfold-1.3.7, checksum-verified aarch64
    release). Existing installations and system packages remain unchanged;
  - host A, approved 2026-12-01, made 2026-12-01, for LMCache 0.5.8
    qualification: ~/sglang-0.5.23-lmcache058-venv (copy of SGLang 0.5.23,
    source-built against its torch 2.14.1+cu130) and
    ~/vllm-0.33.0-lmcache058-venv (copy of vLLM 0.33.0, source-built against
    its torch 2.14.0+cu130), both TORCH_CUDA_ARCH_LIST=12.1 and MAX_JOBS=2.
    Engine and torch versions and package fingerprints remain unchanged;
    normal resolution adjusted dependencies only in the new copies;
  - host A, deliberately not made 2026-12-01:
    ~/vllm-0.34.0-lmcache058-venv. LMCache 0.5.8 caps opentelemetry-api at
    1.40.0 while vLLM 0.34.0 requires 1.45.1 or newer; no override was
    approved for this pair;
  - host A, approved 2026-12-01: ~/embed-reference-venv, CPU-only trusted
    embedding reference vectors, not an engine; also used unmodified for the
    llama.cpp v1.1.0 conversion script for five embeddings models;
  - host A, approved 2026-12-02: ~/llamacpp-v1.1.0-convert-venv, CPU-only,
    using llama.cpp v1.1.0's own conversion requirements for BGE-M3 and
    multilingual E5. sentencepiece 0.2.1 is pinned within the allowed range
    because 0.2.3 requires newer protobuf than those requirements allow.
    Conversion only, not an engine;
  - host A, approved and made 2026-12-04, for qualifying Qwen/Qwen4-35B-A3B
    recipes: llama.cpp 1.1.0+74e7f44 (commit
    74e7f44650e264c311e777cd894e24f9847dc050, CUDA architecture 121a-real);
    SGLang 0.0.0.dev1+gb69214f35 (PR #55182, commit
    b69214f35e86050e9e7663fefb0836c2b630b323, Python 3.12.3, torch
    2.14.1+cu130); and vLLM 0.1.dev1+gdae9b505a (PR #71659, commit
    dae9b505a388eb8ba63e7304ce0dc82ba9e1ed14, Python 3.12.14, torch
    2.14.0+cu130), with checksum-verified elfutils 0.192 built inside its
    venv. Both Python environments keep their Rust toolchains and build caches
    inside the venv. Their upstream torch-pinned cuSPARSELt 0.8.1 wheel has
    the same invalid platform tag that `pip check` reports in the Inkling and
    SGLang 0.5.23 environments. The owner accepted that metadata as-is on
    2026-12-04. Model downloads and qualification use a private directory
    separate from the serving node's store. Build, version, import and file
    integrity checks are not live qualification. Those builds left the
    existing installations, system packages and serving node unchanged.
    The first live llama.cpp check later that day did not qualify the recipe:
    with and without the draft head, the model refused to echo literal control
    markers supplied as user data. The test state was removed; the private
    Keystone 0.2.1 installation prefix and the evidence directory were kept.
    Across three stops the node was unavailable for about 34 minutes in total.
    The node and both original models were back in service after the session;
  - host A, approved 2026-12-01, not yet made: ~/clairic-venv, a fresh
    environment for certifying Clairic extraction models as custom engines.
    Runtime dependencies may be adjusted as needed to load the runtime, with
    every change recorded;
  - owner decisions 2026-12-01, for 0.2.0: target the newest stable release
    of each engine (llama.cpp v1.1.0, vLLM 0.34.0, SGLang 0.5.23,
    TensorFold 1.3.7, LMCache 0.5.8), each audited and then qualified
    separately. Qualify LMCache 0.5.8 with vLLM 0.33.0 and SGLang 0.5.23,
    and vLLM 0.34.0 without LMCache. Build, version and import checks are
    not live qualification. CPU and Fake-engine tests are not qualification;
  - historical, the maintainer's discrete-GPU laptop, approved 2026-12-10 for
    the live check of the installation job settings (#460), made and removed
    that day in a private run directory in the home directory: two
    `vllm==0.35.0` environments (Python 3.12.13, torch 2.14.0, 201 packages)
    and one llama.cpp source build (commit 17152752, CMake 4.5.1, CUDA
    toolkit 13.5), each made by a confirmed `engine install` job and removed
    with `engine uninstall`. On the owner's instruction for this check only,
    the laptop's serving node was stopped for one chat request; it was
    unavailable for up to 26 minutes and served again afterwards. This
    records history and authorizes nothing new;
  - the maintainer's discrete-GPU laptop, approved 2026-12-09 for qualifying
    SGLang 1.0.0 (ADR 0018 amendment A7), in the home directory:
    ~/sglang-1.0.0-venv (Python 3.12.13, checksum-verified PyPI SGLang 1.0.0
    `cp312` `x86_64` wheel with `[tracing]` and `torch-memory-saver==0.0.10`,
    `torch==2.14.1`, `transformers==5.19.0`, `flashinfer-python==0.7.4`,
    `sglang-kernel==0.4.11`, `opentelemetry-{api,sdk,exporter-otlp}==1.46.1`,
    without LMCache; `pip check` clean). Retains its freeze and fingerprint;
    runs only while the laptop's own GPU work is paused. Install, import and
    `engine add` checks are not live qualification;
  - the maintainer's discrete-GPU laptop, approved 2026-12-08 for qualifying
    vLLM 0.35.0 and LMCache 0.6.0rc1 (ADR 0018 amendment A6, ADR 0034
    amendment A5), in the home directory: ~/vllm-0.35.0-venv (Python 3.12.13,
    checksum-verified PyPI vLLM 0.35.0 x86_64 wheel, torch 2.14.0+cu132,
    without LMCache) and ~/vllm-0.35.0-lmcache060rc1-venv (separate venv with
    checksum-verified PyPI vLLM 0.35.0 and LMCache 0.6.0rc1 cp312 wheels
    resolved cleanly together without overrides, preserving torch
    2.14.0+cu132 and the exact vLLM package digest). Each retains its freeze
    and fingerprint; they run only while the owner has paused the laptop's
    own GPU work. Install, import and `engine add` checks are not live
    qualification;
  - the maintainer's discrete-GPU laptop, approved 2026-11-13 for LC13–LC16
    (ADR 0034), in the home directory: separate vLLM 0.33.0 and SGLang 0.5.23
    environments, each with LMCache 0.5.7 source-built against its own torch,
    and vLLM 0.34.0rc1 with LMCache 0.5.7 under the same test-only dependency
    exception as host A. They run only while the owner has paused the laptop's
    own GPU work;
  - the maintainer's discrete-GPU laptop, approved 2026-11-09: the official
    `lmsysorg/sglang:v0.5.22` Docker image, for the live check of #230 (an editable
    SGLang refused at `engine add`); removed after that check, to be pulled again for
    #235's;
  - host A, for extraction-model experiments, approved 2026-11-04:
    the training environment ~/keystone-extract-train-venv, made 2026-11-04 with
    the approved training installer (Python 3.12.3, torch
    2.14.1+cu130, torchvision 0.29.1+cu130, transformers 5.22.1, peft 0.21.2,
    datasets 5.1.0, pillow 13.0.0), then flash-linear-attention 0.6.0 and fla-core
    0.6.0 added (owner approval 2026-11-04, for the Gated DeltaNet kernels); used
    for pilot runs scheduled around live sessions;
  - host B, the same training environment, made the same way (owner approval
    2026-11-04: "use it as well"), so both hosts can train together over the
    direct link;
  - host A, approved 2026-11-10 for live qualification of an extraction-capable
    custom engine (`api: extractions`, T50): a dedicated serving environment
    ~/keystone-extract-serve-venv, created 2026-11-10 with the approved serving
    installer (noneditable install). Its `environment-fingerprint.json` records
    Python 3.12.3, the extraction inference package 0.1.0,
    torch 2.14.1+cu130, torchvision 0.29.1+cu130, transformers 5.22.1,
    peft 0.21.2, pillow 13.0.0, flash-linear-attention 0.6.0 and fla-core 0.6.0;
  - host B, for extraction-model evaluation (owner approvals November
    2026): the evaluation environment ~/keystone-extract-eval-venv, a copy of
    ~/keystone-extract-train-venv plus pdfplumber 0.11.9, reportlab 5.1.0 and their
    dependencies (cffi, charset-normalizer, cryptography, pdfminer.six, pycparser,
    pypdfium2), used for the benchmark; and ~/vllm-0.32.0-extract-venv (approved
    2026-11-19), a byte-for-byte copy of host A's ~/vllm-0.32.0-venv with only the
    extraction patch and its inference package added, for qualifying vLLM's
    extraction capability; its fingerprint and patch hash remain with the
    approved environment's qualification evidence;
  - host B, approved and made 2026-11-29 for a same-GB10 extraction comparison:
    ~/clairic-flash-comparison-venv (Python 3.12.3), an isolated environment
    for Cloudflare's Clairic-flash model and its bundled runtime, both pinned
    at revision `36ad68b999560f56b57ef16a22180f8cb83c6d77` (the 94 snapshot
    files, checked against the published sizes and hashes, sit inside the
    environment). It holds that snapshot's requirements with their lower
    bounds resolved once: 76 aarch64 binary wheels, each hash-checked, among
    them torch 2.13.0, torchvision 0.28.0, transformers 5.10.2, xgrammar 0.2.1,
    kernels 0.13.0, flash-linear-attention 0.6.0 and sgl-deep-gemm
    0.1.5.post3 (lock SHA-256 `6565a860…2c59`, kept in the
    environment with the wheel hashes). The snapshot's FlashInfer and CUTLASS
    requirements are marked x86_64-only and were absent on aarch64, so its
    runtime could not load. Approved and added 2026-11-29, to this
    environment only: the published aarch64 and universal binaries of the
    same pinned versions, FlashInfer 0.6.17 (Python package, cubin and the
    CUDA 13.0 JIT cache) and CUTLASS DSL 4.6.2, with their dependency
    closure: 21 binary wheels, 2,978,035,479 bytes, each hash-checked
    (extended lock SHA-256 `b0f5d9b8…0f56`, kept beside the original). The
    original 76 distributions are unchanged. Nothing was installed from
    source, no pin was substituted and no other environment, driver, CUDA
    or system package changed. The runtime still does not load on GB10: at
    load its pinned DeepGEMM compiles kernels with the system `nvcc`, and
    its SM120 BF16 kernel fails a static assertion. That was not patched.
    Authorized 2026-11-30, to this environment only and as a departure from
    the pinned snapshot: trying a newer DeepGEMM. The newest published
    aarch64 binary, `sgl-deep-gemm` 0.2.9 (wheel SHA-256 `ba65a3af…af46`),
    was installed that day and removed again: import fails with an undefined
    torch symbol under torch 2.13.0; the publisher's build pins torch 2.14.1.
    The previous wheel was restored and all 98 distributions are byte-identical
    to before; the active lock is again `b0f5d9b8…0f56`. Of 24 newer aarch64
    wheels, 12 import and share the original SM120 BF16 header; 12 do not
    import. Six importing prereleases lack verified selector source. No
    replacement was evidenced to fix the failing path, and none was tested
    on GPU. The restored runtime still does not load; no other pin changed.
    A comparison baseline only, never registered as an engine;
  - the lab hosts, approved 2026-11-20, for Thinking Machines' Inkling 2 Mini: SGLang
    built from PR #51926 (commit 92e894ef, the first SGLang source with the model
    and SM121 kernels) in ~/sglang-inkling-pr51926-venv, with its Rust toolchain
    and caches inside the venv, made by the keystone-recipes Inkling comparison's
    `install.sh`; the owner also approved a loader patch in that venv only, so
    attention projections can load as FP8 for a requantized checkpoint; and, for
    reproducing a published community recipe as written, vLLM's
    `vllm/vllm-openai:inkling-2-mini` Docker image pinned by digest
    (`sha256:c2dc759f…`, a 0.35 pre-release);
  - the lab hosts, approved 2026-11-21, for building INT4 checkpoints in the
    compressed-tensors format: an isolated llm-compressor environment
    (~/llmcompressor-venv), a builder only, never registered or run as an engine;
  - maintainers' local machines with a 16 GB GPU, approved 2026-11-21: SGLang 0.5.22
    in a home-directory venv (~/sglang-0.5.22-venv), for qualifying 16 GB recipes,
    with other GPU work paused. Never stop the laptop's serving node. If it
    has a model resident, use another idle host for measurements;
  - earlier, still allowed: SGLang 0.5.20 on both hosts and vLLM 0.29 on host B;
  - historical H100 PCIe 80 GB rentals, 2026-12-03 to 2026-12-04 (UTC):
    the reboot checks for #302 used Keystone 0.1.12 and 0.2.1, a fresh x86_64
    SGLang 0.5.21 installation and Qwen3-0.6B. With the accepted revision
    unchanged across a reboot, two starts failed on 0.1.12; reapplying the
    document recovered. On 0.2.1 the first start succeeded without reapplying.
    This checks that setup, not the original laptop or unified-memory recipes.
    The machines and all session installations were deleted;
  - historical H100 PCIe rentals, 2026-12-04 (UTC): the offline checks for
    #371 used Keystone 0.2.1, SGLang 0.5.21 and vLLM 0.32.0 with a complete
    local Qwen3-0.6B snapshot. Both engines served authenticated chat with
    outbound networking denied. SGLang did not receive the two offline
    switches, so this did not qualify them. A separate managed installation
    of SGLang 0.5.21 failed. The dependency check with an explicit cuda-tile
    1.6.0rc5 wheel did not establish a working SGLang installation. The
    rental machines and everything installed on them were deleted;
  - historical rental with one NVIDIA A40 (46,068 MiB reported), 2026-12-04
    (UTC): the 0.2.2 CLI was installed to check role startup when a discrete
    GPU reading failed and when it recovered. No model was deployed. The test
    state and the machine were deleted. None of these December sessions
    authorizes another rental;
  - historical rented discrete-GPU session (owner approval 2026-11-11),
    scoped to a session that is over; this records history and authorizes
    nothing new: fresh vLLM 0.34.0rc1 and a separate LMCache 0.5.7 copy built
    against its installed torch; tracing-enabled vLLM 0.33.0 and SGLang 0.5.23
    with OpenTelemetry API, SDK and OTLP exporter 1.39.1; SDK-free SGLang
    0.5.23; observational vLLM 0.33.0 with the EM6 header-name recorder hook;
    TensorFold 0.6.6; checksum-pinned static strace 6.3 and Rust 1.99.0.
    Everything was session-local and to be removed with the rental; supplied
    host environments remained read-only. The fresh vLLM 0.34.0rc1/LMCache
    test copy had the 2026-11-12 dependency exception below;
  - historical one-GPU rental (owner approval 2026-11-10), scoped to a
    session that is over; this records history and authorizes nothing new:
    fresh x86_64 CUDA installs of vLLM 0.32.0 and 0.33.0, SGLang 0.5.22 and
    0.5.23, editable SGLang 0.5.23 for #235, LMCache source-built separately
    against each engine's installed torch, llama.cpp v0.9.0, and native
    TensorFold 1.1.5 and 1.2.6 release archives. The original TensorRT-LLM
    entry is historical only under the holdout above. Owner decision
    2026-11-11, item 4 option A, added fresh vLLM 0.34.0rc1 with LMCache
    0.5.7 built against its own torch, without build isolation and with
    engine constraints, for LC13–LC16. The 2026-11-12 dependency exception
    below applied only to that fresh test copy. The old live branch's
    `scripts/live/v020/run.sh` made and removed the session installations
    and recorded their fingerprints with the rows;
  - the rented two-GPU machine of ADR 0035 §14 (owner decision 2026-10-25), for
    its one session, now over (historical; authorizes nothing new): fresh
    x86_64 CUDA installs of vLLM 0.32.0
    (~/vllm-0.32.0-venv), SGLang 0.5.22 (~/sglang-0.5.22-venv) and the llama.cpp
    v0.7.0 build (~/llamacpp-v0.7.0), made and removed by
    `scripts/live/multi-gpu/run.sh`, with their fingerprints recorded with the rows.
  - a rented single-L40S machine (owner decision 2026-11-11, while the lab hosts
    trained), for its one session, now over (historical; authorizes nothing new):
    fresh x86_64 installs of vLLM 0.32.0,
    vLLM 0.33.0 (both `--torch-backend=cu130`), SGLang 0.5.22 and NVIDIA's CUDA
    13.0 toolkit wheels (as `cuda_home`), all in the home directory and deleted
    with the machine (Shadeform, supervised by `scripts/live/shade_session.py`;
    results in `docs/changes/live-checks-l40s-2026-11-11.md`).
  - historical 0.2.0 rental hardware decisions, 2026-11-10: an A100 80 GB
    x86_64 machine substituted for the unavailable RTX PRO 6000 and was
    deleted after its session; then an RTX PRO 6000 Blackwell 96 GB machine
    was approved when available. Each entry was scoped to a session that is
    over, records history and authorizes nothing new. Each had a $20 spend
    cap, deletion supervision by `scripts/live/shade_session.py`, timing and
    memory rows labeled as discrete-GPU evidence, and an optional TensorFold
    0.6.6 baseline for TF3. The old branch's AGENTS.md records 160 GB RAM for
    the A100 machine; its `scripts/live/v020/README.md` records 118 GiB RAM.
    These statements disagree; neither is treated as verified machine sizing.

  **Test-only dependency exception, owner approval 2026-11-12:** only the fresh
  vLLM 0.34.0rc1/LMCache 0.5.7 test copies listed above (including host A and
  the laptop's approved equivalent), never supplied read-only mappings or other
  existing engine environments. LMCache caps `opentelemetry-api <=1.40.0`
  and `opentelemetry-exporter-prometheus <=0.61b0`; this vLLM requires
  `opentelemetry-api >=1.45.1`. The approved resolver override pins
  OpenTelemetry API, SDK and OTLP exporter to 1.45.1 and Prometheus exporter
  to 0.66b1 (which requires SDK `~=1.45.1`). Build LMCache against that
  engine's own torch without build isolation, preserving exact engine, torch
  and kernel constraints. Use `uv --override`, never `--no-deps`.
  Retain the override file and dependency receipt: owner reason, exact packages,
  torch build, source archive fingerprint, vLLM commit, freeze/diff and startup
  receipts; embed the dependency receipt in each override-arm row record.
  Import/model-free loopback health and native-metrics smoke is not cache
  hit/retrieval, inference or sleep qualification and adds no certified row;
  its startup receipt records `row_metrics_verified: false`.

  Use these as they are. Do not create or modify any engine environment without the
  owner's explicit approval, and add each approved one to this list.
- The rented machine (owner decision 2026-10-25, ADR 0035 §14): one x86_64 machine
  with two RTX A6000 48 GB cards, rented by the owner when the implementation is
  ready, was authorized for one session only, now over: MG1–MG14 and the download
  bandwidth test, run with `scripts/live/multi-gpu/run.sh`, which removes everything
  it created; the owner shuts the machine down straight afterwards. This records
  history and authorizes nothing new. The
  other rules here apply to it (one live session at a time, fault injection only by
  signals to Keystone-owned processes, no driver, CUDA or system-package change).
- A rented machine for extraction-model training experiments (owner approval
  in principle 2026-11-04): its GPU model, session length and the script that
  sets it up and removes everything it created come back to the owner before
  anything is rented; the rules above apply to it.
- Two rented H100 80 GB machines (Massed Compute through Shade, owner decision
  2026-11-20), for one session qualifying a vLLM extraction patch only:
  fresh HOME-only x86_64 installs of vLLM 0.32.0 with that patch and of
  its reference runtime, with a $40 spend cap. Both were deleted on
  2026-11-20 after $29.94 of spend.
- Only one live session runs on the hosts at a time.
- Fault injection is limited to signals sent to Keystone-owned processes (PIDs taken
  from ownership evidence) and one bounded external memory allocation. Never change
  firewalls or interfaces.
- Never read or print engine keys or other secrets. The server's SQLite ledger is
  read-only for tests and investigation.
- Native entrypoint denials stay closed until their prerequisites are met.
- Deep-park / collective-RPC paths are security-gated (SPEC §9.1, T21, ADR 0012):
  enabled by default, a host opts out, controls never leave loopback, and they are
  not production-safe. The protections stay mandatory whenever deep parking is on:
  loopback-only engine listener, a per-launch engine key, Keystone's key-guard
  middleware, and no engine control path through host ingress or the router. vLLM
  development mode remains an isolated integration, not a production-hardened one.
- A multi-node group run opens unauthenticated peer listeners on every interface of
  its hosts, and some carry pickled objects, so a reachable peer can likely run code
  as the engine's user (ADR 0012 amendment, ADR 0028 §13).

## Code conventions

- Cite the governing requirement inline where behavior is spec-driven, e.g.
  `// SPEC §6.1: liveness of an HTTP server is not model readiness`.
  `crates/keystone-adapters/src/vllm/adapter.rs` is the reference example.
- Tag tests with their acceptance-matrix ID (`// T16`) so §20 coverage is
  mechanically checkable.
- Uncertainty must retain accounting. Never release a reservation, advance an
  epoch, or replay a dispatch without verified evidence.
