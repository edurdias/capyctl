# One rented GPU session

I prepare this session for the owner's 2026-12-03 decision: the reboot check belongs
on a rental, never a lab machine. Nothing in this branch rents a machine, uses a
provider account, posts an issue comment, or performs a live check by itself.
The AGENTS.md authorization remains **to be confirmed by the owner before the
session**. I follow the one-session, fresh-environment and complete-removal
precedent in ADR 0035 §14, not its historical two-GPU hardware requirement.

## Machine and cost boundary

**The provider must allow a guest `systemctl reboot` that preserves the disk,
SSH access and kernel host name. A restart that destroys the instance or changes
its host name is unsuitable.** I do not substitute a renamed container: a
standalone role refuses `host_name_changed` before the engine starts.

I recommend **one x86_64 machine, one NVIDIA RTX 4090 24 GB or L40S 48 GB**;
one GPU is sufficient, two are unnecessary. I ask for 8 CPU cores, 64 GB RAM,
an Ubuntu 24.04 LTS image with its NVIDIA driver and CUDA 13.0 toolkit already
installed, SSH by key and root or passwordless sudo. The driver's reported CUDA
capability must be at least 13.0. I prefer an Ada GPU (compute capability 8.9),
not a new architecture requiring unplanned toolchain work.

I reserve **150 GB disk, at least 120 GiB free**. My estimate is 30 GB for the
SGLang/vLLM environments and their shared downloads, 2 GB for the model, 15 GB
for Python, kernels and caches, 10 GB for releases/state/backups/evidence, and
about 60 GB spare for optional adoption/installation, build scratch and resolver
variation. I do not install drivers, system packages or a system CUDA toolkit.
The image must already provide Bash, Python 3, curl, tar/gzip/xz, sha256sum,
findmnt (filesystem UUID available), timeout, setsid, rsync, Git >=2.37, C/C++
compilers, make, NVIDIA tools, strace, unshare, ip and jq. Optional D also needs
bubblewrap (`bwrap`). No tokens are needed on the machine; the model is public.

| Stage | Expected time | Stop boundary |
|---|---:|---|
| Local preparation, before billing | 5–10 min; optional feature build 10–30 min | Missing published assets or feature provenance: do not rent yet |
| Setup: releases, SGLang, full pinned source | 15–30 min | No idle GPU, CUDA 13, disk UUID or free space: stop before installation |
| A: 0.1.12 Ready, stop, reboot, two starts, reapply | 10–20 min | Reconnect at most 10 min; Ready at most 10 min per start |
| A: state backup, 0.2.0 Ready, stop, reboot, first start | 10–20 min | Any failed fixed-version first start: preserve evidence, stop later stages |
| Optional A adopted restart-parked wake (`--adopt`) | 20–40 min | Separate environment/LMCache installation or parked prerequisite failure: stop, no fabricated wake |
| B: selected published 0.2.x, preflight, chat, park/wake | 10–15 min | Stop on state mutation, wrong ownership result or failed serving |
| C: vLLM installation and four network-isolated arms | 20–35 min | Bound each arm; record actual failures, no dependency repair during an arm |
| Optional D: installer and negative rows | 20–40 min | Last, separate feature state; incomplete strict lock is explicitly blocked |
| Final collection and cleanup proof | 2–5 min | Failed evidence copy: retain remote evidence; no false cleanup claim |

I expect the core session in about **1.5–2.5 hours**, or **3–4 hours with optional
stages**. The default whole-session deadline is four hours; `--max-seconds` can
raise it to at most five. Every remote stage also has a 45-minute timeout,
ordinary SSH has 30 seconds, transfers 45 seconds, and an unexpected disconnect
has five minutes. I require an owner-set provider spend/termination cap before
starting; the workstation runner cannot enforce deletion through a provider.
I stop the rental immediately after collection/cleanup or at the owner's cap,
including when SSH never returns. I do not leave it idle for analysis.

## What is fixed before access arrives

I use the published 0.1.12 and 0.2.0 checksum-verified x86_64 archives, not a
source build. `--release-version 0.2.1` additionally selects the published
0.2.1 assets when available; it fails if the release is absent, never substitutes
`main` or an RC. As of preparation, 0.2.0 is published and 0.2.1 is not.
Without a newer release, B's lifecycle still runs but preflight is recorded
`skip`, since published 0.2.0 has no preflight command. That is not 0.2.1
qualification.

I keep one **SGLang 0.5.21** environment for both sides of A and for B. The
`v0.1.12:docs/guide/install-engines.md` lists 0.5.21 and 0.5.20; its SGLang
example uses 0.5.21, torch 2.13.0/CUDA 13. The original #302 report identifies
an SGLang engine pack but does **not** state its exact SGLang version, so I do
not claim an exact reproduction of that unrecorded tuple. The same .21 version
is supported in 0.2.x. I use managed Python 3.12.12 and pinned uv 0.12.0; each
fresh install records its resolved freeze and package metadata/RECORD hashes,
Python hash, engine version and CUDA/GPU facts. I do not override dependency
conflicts or mutate any supplied environment. C adds vLLM 0.32.0/CUDA 13.

I choose [Qwen/Qwen3-0.6B](https://huggingface.co/Qwen/Qwen3-0.6B), an ungated
Apache-2.0 chat model with about 1.5 GB BF16 weights, pinned to
`c1899de289a04d12100db370d81485cdf75e47ca`. I download the complete snapshot,
including tokenizer, chat template and generation configuration, once into the
private root and retain its file manifest. A's deployments use that local source;
the result records the public source and exact revision. This small model keeps
24 GB ample and kernel/download time short; it is not a model-size benchmark.

### Optional feature binary, built on the workstation before renting

I do not ship unreleased engine installation as a 0.2.x feature. D uses PR #357's
`feat/engine-install-spec` commit
`b29a0f402d09b851c0d0f6d7a2f23ceacfefbf46` and a separate state/config/home.
On this x86_64 workstation, with the repository's pinned Rust and protoc already
available, I prepare it without changing the active checkout:

```bash
FEATURE_ROOT="$PWD/target/rental-feature"
mkdir -p "$FEATURE_ROOT/bin"
git worktree add --detach "$FEATURE_ROOT/source" b29a0f402d09b851c0d0f6d7a2f23ceacfefbf46
(cd "$FEATURE_ROOT/source" && CARGO_TARGET_DIR="$FEATURE_ROOT/build" \
  RUSTFLAGS="--remap-path-prefix=$HOME=/home/me" \
  cargo build --release --locked -p capyctl-cli --target x86_64-unknown-linux-gnu)
cp "$FEATURE_ROOT/build/x86_64-unknown-linux-gnu/release/capyctl" "$FEATURE_ROOT/bin/capyctl"
printf '%s\n' b29a0f402d09b851c0d0f6d7a2f23ceacfefbf46 >"$FEATURE_ROOT/bin/source-commit"
sha256sum "$FEATURE_ROOT/bin/capyctl"
```

I check its ELF interpreter/glibc requirements against the chosen Ubuntu image
before billing, retain the compiler version and binary SHA-256, and supply
`--install-binary "$FEATURE_ROOT/bin/capyctl"`. I never build Rust on the rental.
The pinned description is `install-description.json`; a new feature commit
requires a fresh description/interface review, not silently changing the pin.

## Start, resume and cleanup

I ask the owner only to rent the shape above with the preinstalled prerequisites,
confirm the new AGENTS.md paragraph and hand over SSH access. I configure an SSH
alias locally; no destination or private name goes into tracked files/results.
I launch the driver in a persistent workstation terminal, under the owner's
independent cost cap:

```bash
OUT="$PWD/target/live/rental/session"
scripts/live/rental/run.sh --dry-run
scripts/live/rental/run.sh --ssh "$SSH_ALIAS" --out "$OUT" \
  --owner-confirmed --persistent-reboot --release-version 0.2.1
# Optional, selected on the first invocation, never added silently on resume:
# --adopt --install-binary "$FEATURE_ROOT/bin/capyctl"
```

I use the same `--out`, release and options to reconnect/resume. Settings must
match. The remote state cursor and unique session token live under one mode-0700
`/home/me/cr-<session-id>` root. I compare filesystem UUID, machine-id hash,
root/state inode, token and host-name hash after every reboot, and require a
changed kernel boot ID. Missing/replaced disk or state and changed host names
stop the session; I do not initialize a replacement session to hide the loss.

I persist stage success and verified role/GPU shutdown before requesting a
reboot, collect that evidence first, and reconnect for at most ten minutes.
I never blindly repeat an issued reboot. A disconnected stage runs independently
of SSH and can be observed again. A completed command is not repeated on resume;
an interrupted command without a recorded exit is ambiguous and stops rather
than repeating a plain Start. After inspecting evidence, `--resume-stage`
re-enters an interrupted stage but still does not override ambiguous commands.
I do not manually remove command markers to make a run pass.

I collect results on every poll, before each reboot and before deletion. Only
allowlisted text exports leave the machine: status, source/version hashes,
engine-log tails, inventory/placement lines, chat answers and result records.
Credentials, state databases, backups and arbitrary process environment/argv
are not copied. Known private paths/host identifiers and token-shaped values
are redacted before transfer. I do not print engine keys or use a hub token.

`results/results.tsv` has `row`, `part`, `verdict`, `reason` columns, following
the existing live harness. `results/ledger.jsonl` uses the certification campaign
core fields (`id`, `verdict`, `reason`, evidence and timestamps), extended with
part, selected release and hashed machine/session provenance. `observed` means
an experimental outcome, not a certification pass. `session.json` is the durable
stage/reboot record; `SHA256SUMS` fingerprints the exported evidence. A successful
runner process is not certification of an absent/blocked/observational row.

Everything installed stays under the private root: published archives/binaries,
managed Python, uv, environments, models, caches, feature state and backups.
`created.json` is the cleanup manifest. C uses ephemeral network/user namespaces,
not host firewall rules, OS users, interfaces or packages; namespace processes
must exit before cleanup can pass. There is no outside-root install to retain.
Cleanup drains only the session role, stops its identity-verified PID, checks for
remaining GPU processes, validates the manifest, removes the private root and
returns `CLEANUP_OK`; the driver records that proof locally. On a failed final
copy I retain remote evidence, and the owner still ends billing at the cap.

```bash
scripts/live/rental/run.sh --ssh "$SSH_ALIAS" --out "$OUT" \
  --owner-confirmed --persistent-reboot --purge-only
```

## Exact order and evidence decisions

### A — #302, first

I read the [whole issue thread](https://github.com/edurdias/capyctl/issues/302),
including its three latest corrections. The stored-revision digest includes the
kernel boot ID. PR #327 uses the inventory published at this start instead.
The earlier changed-container-hostname theory was withdrawn: standalone refuses
the changed name. A real guest reboot changes the digest without that refusal.

1. On published 0.1.12/.21 I register SGLang, deploy `rental-a`, start to Ready,
   record one chat, accepted revision/status/inspect/placement/engine tails,
   stop the deployment and stop the role cleanly with retained state.
2. After reboot and identity checks, I start the role and issue **one plain
   `start deployment rental-a --wait`**, without deploying again. I retain its
   exact exit, refusal code/message, JSON status and engine tail. I expect
   `sglang_startup_failed: placement_failed`, but record any other result.
3. I issue **one more plain Start**, still without reapplication. Whether it
   succeeds is an open question; I record the exact command and outcome, not
   the earlier assumption that a retry is a remedy.
4. Only now I capture the existing revision, apply the same document with that
   revision, start to Ready/chat, then stop deployment and role. If reapplication
   does not recover Ready, I stop rather than upgrade a broken baseline.
5. With the role stopped I tar state/config and record its hash before using
   0.2.0. Migration is forward-only: I never run 0.1.12 on migrated state. I
   validate/start the kept revision on 0.2.0, Ready/chat, stop and reboot again.
6. I start the role and run exactly one plain Start of the kept revision. I
   require Ready on that first attempt and retain status JSON (`--json` is the
   CLI's alias for `--format json`), inventory publication lines and placement
   evidence. If it fails, I retain `placement_mapping_missing`,
   `placement_digest_mismatch` or `placement_observation_failed` as actually
   emitted and stop; I do not retry/redeploy to hide the first result.
7. Only with `--adopt`, I create a second environment, SGLang .22 plus LMCache
   .5.6, with resolver constraints preserving the engine/torch tuple. Plain .21
   `restart_only` cannot create the retained park this path needs. I create
   `rental-adopt` with required LMCache, park it, stop only the role without
   draining, reboot, require adoption as parked and wake it without reapplying.
   Failure blocks this optional row, not an inference that the core result
   covered adoption. The default cleanly omits this additional environment/reboot.

I retain physical GPU UUID/PCI identity, old/new boot IDs, model manifest,
SGLang/torch freeze, CapyCTL versions and accepted revisions across these steps.
This is one rental's evidence, not a claim to reproduce every original machine.

### B — published 0.2.1 checks

I take the version as `--release-version`; no unpublished binary substitutes.
Before the first migration/start of that selected release I back up stopped
state. I snapshot every state-directory entry's content hash, inode, mode,
ownership, size, mtime and ctime before/after stopped-state preflight; atime is
excluded because observation itself may update it. I require accepted/unheld
with exit 0 and identical snapshots. Against the running role I require held
ownership (`controller_owned`, exit 6); I retain snapshots diagnostically but
do not confuse normal concurrent role writes with preflight mutation.
I deploy `rental-b` with deep parking, obtain Ready and an actual chat answer,
park/wake, obtain another answer, and capture text/JSON status before clean stop.

### C — #371, both engines with outbound networking denied

I use a full already-fetched local source and stopped serving role. Each engine
runs twice under the release binary, in its own disposable network/user
namespace with loopback up but no external interface: first without offline
switches, then with both approved environment values `HF_HUB_OFFLINE=1` and
`TRANSFORMERS_OFFLINE=1`. I do not inject unapproved flags. strace follows role
and engine descendants for `connect` attempts; the trace and engine tails
identify actual targets/errors and separate loopback from outbound attempts.
I verify namespace isolation and GPU access; failure is blocked evidence, never
a successful offline startup. C does not touch host SSH networking.

For each arm I keep profile approval, source file manifest, exact environment
switch choice, trace, start exit/elapsed time/status/engine log and chat if
Ready. I record what starts and what tries to connect. I compare against the
complete source list; a missing-file error is recorded by its actual filename.
A successful small complete source is not proof that every partial source is
safe, nor permission to set the switches unconditionally in production.

### D — optional, last; unreleased ADR 0044

I use separate feature state/home and the pinned description. I preserve preview
operation ID/digest, origins/commands/limits, confirm that digest, watch the
durable job to completion, retain receipt/download/command provenance, then
separately `engine add`, deploy and serve the model. I request uninstall while
in use and retain the refusal; I cancel a second admitted installation while
running and inspect accounting/worker exit/retained bytes before cleanup.

I check user namespaces and exercise the pinned bubblewrap sandbox path, recording
read-only inputs, writable build and denied outbound access. **A full strict
engine installation remains blocked until a complete valid strict artifact lock
is available.** The pinned branch requires a hash-locked Python interpreter as
an uncompressed POSIX tar over HTTPS, plus complete dependency artifacts;
ordinary compressed Python distributions are not accepted. I do not invent an
artifact origin, upload a Python archive or describe a sandbox probe as strict
installation qualification. The exact needed lock/origin is an offline-unresolved
input, surfaced as a blocked D row; A–C do not depend on it.

## Issue-comment templates — fill, review, do not auto-post

### #302

> I ran the retained-state reboot check on one rented x86_64 [GPU] with the
> published CapyCTL [versions], SGLang [version/fingerprint] and Qwen3-0.6B at
> `c1899de289a04d12100db370d81485cdf75e47ca`. The same disk, state directory,
> kernel host name and GPU identity survived; boot IDs changed [evidence].
> On 0.1.12 the first plain Start returned [exit/code/message], the second
> plain Start returned [actual result], and only then reapplication returned
> [result]. On 0.2.0 the first plain Start after reboot returned [result], with
> no reapplication. The inventory publication/accepted revision/placement
> evidence is [paths/hashes]. Optional adopted restart-parked wake: [result or
> explicitly not run]. I did not test the originally reported machines or
> establish whether they rebooted or reapplied their documents. [Any remaining
> caveat/refusal]. CPU and Fake-engine tests are not qualification.

### #371

> I tested published CapyCTL [version] on one rented x86_64 [GPU], with
> SGLang [version/fingerprint] and vLLM [version/fingerprint]. Each arm used the
> same complete local Qwen3-0.6B snapshot at [revision/manifest hash], with
> outbound networking denied by an ephemeral namespace and loopback retained.
> SGLang without/with the two offline switches: [Ready/chat/refusal and
> connection attempts]. vLLM without/with: [actual results]. Evidence is
> [ledger/trace/status/log paths and hashes]. The source contained [tokenizer,
> template, processor/config files]; missing-file errors were [actual names or
> none]. These results [support/do not support] offline switches for this
> complete source only; I did not qualify arbitrary partial sources. No host
> firewall, driver or package was changed, and cleanup proof is [path/hash].

## Offline verification

```bash
bash -n scripts/live/rental/*.sh
shellcheck --version                       # must be 0.11.0, repository pin
shellcheck scripts/live/rental/*.sh
python3 -m py_compile scripts/live/rental/*.py
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts/live/rental -p 'test_*.py'
scripts/live/rental/run.sh --dry-run
```

I test priority ordering, optional ordering, fake-file resume across a changed
boot ID, refusal without reboot preconditions, unchanged disk/state/host identity,
cleanup-manifest containment and non-repetition of ambiguous commands. These CPU
checks establish runner logic only. I cannot decide offline whether the provider
preserves guest identity, either engine reaches Ready offline, the old plain retry
succeeds, the new first launch survives reboot, live preflight leaves state
unchanged, or the installer actually finishes/cancels/enforces confinement.
