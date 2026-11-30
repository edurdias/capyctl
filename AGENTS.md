# CapyCTL — working agreement

Rust controller for managing inference-engine deployments on hardware that cannot
keep all model weights resident. The primary audience is home users and prosumers
running models on GPU machines they own.

Current phase: 0.2.0 release candidate 1, prepared from `main`; its new features
and fixes still need their live qualification gates. Earlier multi-node
qualification covered vLLM and SGLang with deep parking and TensorFold TP2;
earlier decision-model qualification covered `api: decisions` on llama.cpp and
SGLang, ready on a fixed decision and served at `/v1/systemone`.
Custom engines (ADR 0031) run from a manifest added with
`capyctl engine add --custom`, loopback-only, confirmed and pinned, restart only
on one machine. Releases are
published as GitHub releases; release candidates as
pre-releases.

This file is the working agreement for every contributor, human or coding agent.

## Authoritative documents

Read these in order when orienting. Lower entries never override higher ones.

1. `docs/SPEC.md` — authoritative product requirements, MUST/MUST NOT, delivery
   gates (§18) and the T01–T53 acceptance matrix (§20).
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
  services or customers that run CapyCTL, or their internal identifiers
  (recipe, build or node IDs), in tracked files, test fixtures, commit
  messages, pull request titles and bodies, issues or release notes. Describe
  such a setup by what it is ("another CapyCTL installation", "a production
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
  `~/.cache/capyctl-ci/`). Run it before every push.
- `scripts/ci-local.sh --deep` adds the authoritative core suite
  (`cargo test -p capyctl-adapters -p capyctl-store -p capyctl-controller
  -p capyctl-management -p harness --all-targets --no-fail-fast --locked --
  --test-threads=4`) and the full workspace suite (`cargo test --workspace
  --all-targets --no-fail-fast --locked`). It is required before every merge
  and in every final review, and its result goes in the PR body. Deep steps run
  without limits in the normal `target` dir; `--ci-shape` applies the CI limits
  to them too.
- Other flags: `--list`, `--only <step>`, `--no-limits`.

Installer changes also run `scripts/test-install.sh`; packaging changes run
`scripts/verify-packaging.sh`.

One owned-state test spawns a child process that reports a nested summary; the
distinct test total excludes that duplicate.

**CPU and Fake-engine tests are not qualification.** Passing tests never establish
that a native engine recipe works. Say so explicitly in any status claim.

GitHub Actions runs CPU checks and site checks once the repository is public;
all workflows skip execution while it is private. Local verification remains
required when hosted checks have not run. The manual release workflow builds
and verifies both Linux architectures and uploads artifacts; it never publishes.
See `docs/operations/releasing.md`. Work on a branch and open a PR against `main`;
never push to `main` directly. Never publish a GitHub release; the owner publishes.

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
- Do not change engine environments, drivers, or reboot hosts. The engine virtual
  environments in use, all owner-approved (list updated 2026-11-29):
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
    capyctl-recipes (Qwen3.8-27B NVFP4); not an engine; and MiaAI-Lab's exllamav3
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
  - the maintainer's discrete-GPU laptop, approved 2026-11-09: the official
    `lmsysorg/sglang:v0.5.22` Docker image, for the live check of #230 (an editable
    SGLang refused at `engine add`); removed after that check, to be pulled again for
    #235's;
  - host A, for extraction-model experiments, approved 2026-11-04:
    the training environment ~/capyctl-extract-train-venv, made 2026-11-04 with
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
    ~/capyctl-extract-serve-venv, created 2026-11-10 with the approved serving
    installer (noneditable install). Its `environment-fingerprint.json` records
    Python 3.12.3, the extraction inference package 0.1.0,
    torch 2.14.1+cu130, torchvision 0.29.1+cu130, transformers 5.22.1,
    peft 0.21.2, pillow 13.0.0, flash-linear-attention 0.6.0 and fla-core 0.6.0;
  - host B, for extraction-model evaluation (owner approvals November
    2026): the evaluation environment ~/capyctl-extract-eval-venv, a copy of
    ~/capyctl-extract-train-venv plus pdfplumber 0.11.9, reportlab 5.1.0 and their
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
    and caches inside the venv, made by the capyctl-recipes Inkling comparison's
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
    with any other GPU workload on that machine stopped while testing;
  - earlier, still allowed: SGLang 0.5.20 on both hosts and vLLM 0.29 on host B;
  - the rented two-GPU machine of ADR 0035 §14 (owner decision 2026-10-25), for
    its one session only: fresh x86_64 CUDA installs of vLLM 0.32.0
    (~/vllm-0.32.0-venv), SGLang 0.5.22 (~/sglang-0.5.22-venv) and the llama.cpp
    v0.7.0 build (~/llamacpp-v0.7.0), made and removed by
    `scripts/live/multi-gpu/run.sh`, with their fingerprints recorded with the rows.
  - a rented single-L40S machine (owner decision 2026-11-11, while the lab hosts
    trained), for its one session only: fresh x86_64 installs of vLLM 0.32.0,
    vLLM 0.33.0 (both `--torch-backend=cu130`), SGLang 0.5.22 and NVIDIA's CUDA
    13.0 toolkit wheels (as `cuda_home`), all in the home directory and deleted
    with the machine (Shadeform, supervised by `scripts/live/shade_session.py`;
    results in `docs/changes/live-checks-l40s-2026-11-11.md`).

  Use these as they are. Do not create or modify any engine environment without the
  owner's explicit approval, and add each approved one to this list.
- The rented machine (owner decision 2026-10-25, ADR 0035 §14): one x86_64 machine
  with two RTX A6000 48 GB cards, rented by the owner when the implementation is
  ready, is authorized as a live host for one session only: MG1–MG14 and the
  download bandwidth test, run with `scripts/live/multi-gpu/run.sh`, which removes
  everything it created; the owner shuts the machine down straight afterwards. The
  other rules here apply to it (one live session at a time, fault injection only by
  signals to CapyCTL-owned processes, no driver, CUDA or system-package change).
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
- Fault injection is limited to signals sent to CapyCTL-owned processes (PIDs taken
  from ownership evidence) and one bounded external memory allocation. Never change
  firewalls or interfaces.
- Never read or print engine keys or other secrets. The server's SQLite ledger is
  read-only for tests and investigation.
- Native entrypoint denials stay closed until their prerequisites are met.
- Deep-park / collective-RPC paths are security-gated (SPEC §9.1, T21, ADR 0012):
  enabled by default, a host opts out, controls never leave loopback, and they are
  not production-safe. The protections stay mandatory whenever deep parking is on:
  loopback-only engine listener, a per-launch engine key, CapyCTL's key-guard
  middleware, and no engine control path through host ingress or the router. vLLM
  development mode remains an isolated integration, not a production-hardened one.
- A multi-node group run opens unauthenticated peer listeners on every interface of
  its hosts, and some carry pickled objects, so a reachable peer can likely run code
  as the engine's user (ADR 0012 amendment, ADR 0028 §13).

## Code conventions

- Cite the governing requirement inline where behavior is spec-driven, e.g.
  `// SPEC §6.1: liveness of an HTTP server is not model readiness`.
  `crates/capyctl-adapters/src/vllm/adapter.rs` is the reference example.
- Tag tests with their acceptance-matrix ID (`// T16`) so §20 coverage is
  mechanically checkable.
- Uncertainty must retain accounting. Never release a reservation, advance an
  epoch, or replay a dispatch without verified evidence.
