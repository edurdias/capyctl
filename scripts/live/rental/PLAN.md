# One rented GPU session

I prepare this session for the owner's 2026-12-03 decision: use Shadeform for
one rented GPU session, never reboot a lab machine, and spend at most $20.
AGENTS.md records that authorization. I have only queried public documentation,
the read-only offer/key-name listings and CLI dry runs; I have not created,
restarted or deleted an instance. I follow ADR 0035 §14's session-local
environments, fingerprints and complete-removal precedent.

## Release 0.2.2 E-only continuation — no launch during preparation

This is a **new session on a different machine**, not an extension of the
machine that produced A/B/C. Use a fresh output directory. E runs the local
0.2.2 release assets from `/var/tmp/capyctl-webui/release-0.2.2`, installed with
their published-style installer and verified SHA256SUMS. `e-release.json`
independently pins release commit `3c4c4930fb171c749ebedc5d711d2718a6184e28`.
It does not change D's separate `feature-source-commit`; E needs no feature
binary, model, engine environment, private toolkit or UV download.

For this continuation, these limits supersede the full-session examples below:
set the provider's independent **spend trigger to at most $10.00**, lowered
further if the confirmed remaining campaign budget is smaller, and its absolute
deletion deadline to **no more than 90 minutes from creation**. At approximately
$8.89 already spent, $10 leaves the $20 campaign cap intact. Scheduling latency
is not an exact financial ceiling. The wrapper must also use that same deadline,
collect evidence and delete its own instance regardless of the runner's exit.
Only the owner/orchestrator provisions or deletes; this preparation launches
nothing. E's driver limit is 1800 seconds; combined E/D is capped at 4800,
leaving ten minutes within the 90-minute deadline for collection/deletion.

Exact E launch arguments, after owner-controlled provisioning and an idle-image
preflight (SSH alias/key are provided out of band):

```bash
umask 022
E_OUT=\"$HOME/.cache/capyctl-agent-tmp/rental-session/e-0.2.2\"
scripts/live/rental/run.sh \\
  --ssh \"$SSH_ALIAS\" --ssh-key \"$SSH_KEY\" --out \"$E_OUT\" \\
  --owner-confirmed --only-e --release-version 0.2.2 \\
  --local-assets /var/tmp/capyctl-webui/release-0.2.2 --max-seconds 1800
```

Append `--dry-run` for offline acceptance; it does not connect. Do not add
`--persistent-reboot`, `--adopt` or `--install-binary` to E-only. When the final D
feature pin, binary and local installer audit are ready, a **separate fresh**
combined session may instead use these exact arguments:

```bash
scripts/live/rental/run.sh \\
  --ssh \"$SSH_ALIAS\" --ssh-key \"$SSH_KEY\" --out \"$DE_OUT\" \\
  --owner-confirmed --only-de --release-version 0.2.2 \\
  --local-assets /var/tmp/capyctl-webui/release-0.2.2 --max-seconds 4800 \\
  --install-binary \"$FEATURE_BIN\"
```

`--only-de` runs setup, release E, then independently pinned feature D; it never
replays A/B/C. D alone remains available through `--only-d`. Do not use combined
mode until D's source pin and supplied binary provenance agree.

E uses implicit standalone defaults, overriding only private HOME/XDG/state
and loopback listener addresses. It deliberately creates **no deployments**:
the empty accepted-revision/fingerprint set is recorded, not a deployment
reapplication or resizing claim. Every E row records expected versus observed
and continues on a mismatch:

* E1: real GPU tool, Ready, generated device domains and revision; clean stop,
  then immutable read-only SQLite policy/deployment inspection.
* E2: the existing stopped state with `nvidia-smi` failing exit 9, “No devices
  were found.” Require `device_unobserved`, exit 4 after roughly 30–40 seconds,
  tool/recovery advice, identical full state-tree hashes/paths/modes/sizes/times,
  and unchanged stored policy/deployment revisions/fingerprints. The comparison
  includes controller.lock and SQLite files; no CLI client runs during E2.
* E3: the tool fails until a session-local timestamp ten seconds after role
  launch, then delegates to the real executable. Require Ready after retries,
  the original revision/domains and no memory-shape notice.
* E4: real tool again, same revision/domains, no migration.
* E5: a second, initially empty state starts with the failing tool, records the
  exact unified-fallback warning, reaches Ready and exits 0 on clean stop.
  Restart with the real tool and record the actual migration, or
  `host_name_changed` exit 2 with the retained saved name/policy. These are
  distinct outcomes, not an inferred successful migration.
* E6: verify all recorded role births have exited, all created mount namespaces
  have no remaining members (including root-owned wrappers), and host mount/tool
  fingerprints are unchanged; only then remove both private state directories.
  Unsafe cleanup retains state and makes final purge refuse deletion.

Injection uses `sudo unshare --mount --propagation private`, binds the real tool
onto a private placeholder before masking the executable the release actually
resolves, then drops to the original UID/GID/groups before role execution.
The retry stub delegates through that preserved bind; it cannot recurse into
itself. No host mount, driver, package, service, device node, hostname or policy
is changed. Roles lead their own sessions; cleanup signals only positive,
owned, birth/UID/argv-verified role pids through pidfds, never a recorded group.
Startup waits are at most 80 seconds, shutdown 20 seconds plus wrapper reaping,
namespace proof 25 seconds, and the E worker 900 seconds. Tool calls and all
role logs remain evidence; the full state database/credentials are never exported.

Offline acceptance validates every E command vector against the actual 0.2.2
x86_64 binary, fake-harness state-mutation/retry/recovery cases, shell syntax,
ShellCheck 0.11.0, Python compilation, rental unit tests and both dry plans.
It does **not** qualify GPU fault injection, private mount creation, sudo/group
drop, real retry timing, fallback/migration or namespace disappearance. Those
require the later authorized machine run; no privileged namespace is attempted
on this workstation.


## Machine and cost boundary

**I use a real guest reboot, never power-off, stop/start, resize or replacement.**
The selected provider must preserve the disk; after every reboot the runner
requires the same disk UUID, state directory, kernel host name and a new boot ID.
A changed host name remains a failure (`host_name_changed`), not a container
workaround.

I recommend Shadeform's **Scaleway H100, `paris-france-1`**, one H100 80 GB,
24 x86_64 vCPUs, 240 GB RAM and 1000 GB advertised disk, with the exact image
`ubuntu24.04_cuda13.0_shade_os`. It was available at **$3.30/hour**, or **$13.20
for four hours**, in the read-only catalog query on 2026-12-03. One GPU is enough.

**Ubuntu 24.04 / glibc 2.39 is a hard requirement.** I checked the local 0.2.1
x86_64 binary: it needs `GLIBC_2.39`; the owner confirmed the same minimum for
0.1.12 and the other published binaries. Ubuntu 22.04's glibc 2.35 cannot run
them. The runner checks this before GPU inspection, upload or remote mutation
and refuses rather than changing the system.

I select guest `sudo reboot` on Scaleway because its
[storage lifecycle table](https://www.scaleway.com/en/docs/instances/reference-content/understanding-scratch-storage/)
explicitly keeps scratch data for both API/console reboot and guest `reboot`.
The [GPU-specific guide](https://www.scaleway.com/en/docs/gpu/how-to/use-scratch-storage-h100-instances/)
also says a simple reboot keeps H100/L40S scratch while a full stop/start erases
it. The [H100 datasheet](https://www.scaleway.com/en/docs/instances/reference-content/instances-datasheet/#h100-instances)
names AMD EPYC 9334/x64. I still require an idle GPU, root or passwordless sudo,
the installed driver reporting CUDA 13.0 or newer, and 120 GiB free on the root
filesystem containing the private home-directory root. I do not use `/scratch`,
even when its advertised capacity is larger: a provider may erase it on stop.

### Read-only offer comparison

These offers were available on-demand with one GPU and the numerical RAM/disk
minimum on 2026-12-03. Availability is not reserved; I requery before creation.
The [catalog](https://docs.shadeform.ai/api-reference/instances/instances-types)
reports prices in cents/hour and provides no `restart_supported` or hostname
preservation field. I do not mark the conditional rows launch-ready.

| Provider / type | Region(s) | GPU GB / RAM GB / disk GB | Image | $/hour | Four hours | Decision |
|---|---|---:|---|---:|---:|---|
| Scaleway / H100 | Paris `paris-france-1` | 80 / 240 / 1000 | Ubuntu 24.04, CUDA 13.0 | 3.30 | 13.20 | Recommended; documented guest reboot preservation |
| Vultr / A40 | Los Angeles `losangeles-usa-1`; London `london-uk-1` | 48 / 120 / 1400 | Ubuntu 24.04, CUDA 12.4 | 1.86 | 7.44 | Conditional fallback: driver/toolkit 13 and provider reboot behavior must be confirmed first |
| Vultr / A100_80G | Newark `newark-usa-1` | 80 / 120 / 1400 | Ubuntu 24.04, CUDA 12.4 | 2.60 | 10.40 | Same unresolved prerequisites as A40 |
| Massed Compute / A6000_plus | Des Moines, Wichita, Kansas City | 48 / 64 / 256 | Ubuntu 22.04, CUDA 13.0 | 0.57 | 2.28 | Incompatible glibc; not a fallback for these assets |
| Massed Compute / RTX6000Ada | Des Moines, Kansas City | 48 / 80 / 350 | Ubuntu 22.04, CUDA 13.0 | 0.74 | 2.96 | Incompatible glibc |
| Massed Compute / L40 | Kansas City, Des Moines | 48 / 72 / 625 | Ubuntu 22.04, CUDA 13.0 | 0.89 | 3.56 | Incompatible glibc |
| Massed Compute / L40S | Kansas City | 48 / 72 / 625 | Ubuntu 22.04, CUDA 13.0 | 0.98 | 3.92 | Incompatible glibc |
| Excess Supply / RTX4090 | Oslo `oslo-norway-3` | 24 / 70 / 850 | Ubuntu 22.04, CUDA 12.8 | 0.60 | 2.40 | Incompatible glibc; CUDA 13 also unconfirmed |
| Excess Supply / RTX5090 | Oslo `oslo-norway-3` | 32 / 120 / 900 | Ubuntu 22.04, CUDA 12.8 | 0.65 | 2.60 | Incompatible glibc; not needed here |

I prefer the A40 as a fallback only after its unresolved prerequisites are
confirmed; I do not automatically substitute it. There is no second currently
available offer in this shortlist with both the advertised Ubuntu 24.04/CUDA 13
image and the same published reboot-storage evidence. Neither source guarantees
unchanged kernel host names; the runner checks that live and stops if it changes.
For comparison, [Massed Compute documents](https://vm-docs.massedcompute.com/docs/running-instances/instance-elements)
that guest stop keeps billing at the full rate and deletion destroys data.
I never use shutdown as a cost-control mechanism.

Shadeform's [restart API](https://docs.shadeform.ai/api-reference/instances/instances-restart)
keeps status `active`; its [guide](https://docs.shadeform.ai/interfaces/api#restarting-the-instance)
warns that HTTP 200 only accepts the request. `--reboot-mode shade --instance
UUID` supports that alternative from the workstation, but I do not assume its
provider-specific mapping preserves state. For the recommended offer the launch
command below explicitly uses `--reboot-mode guest`.

I reserve **150 GB disk, at least 120 GiB free**. My estimate is 30 GB for the
SGLang/vLLM environments, session-private CUDA toolkit and their shared downloads, 2 GB for the model, 15 GB
for Python, kernels and caches, 10 GB for releases/state/backups/evidence, and
about 60 GB spare for optional adoption/installation, build scratch and resolver
variation. I do not install drivers, system packages or a system CUDA toolkit.
If `nvcc` is absent or is not CUDA 13.0, I use pinned NVIDIA CUDA 13.0 wheels
in another private managed-Python environment, with compiler, headers, NVVM,
runtime and libraries under the session root. A newer system compiler can emit
PTX unsupported by the driver baseline. I record wheel freeze and fingerprints.
I use copied uv and managed Python for every fresh environment; the image does
not need uv, `python3-venv` or ensurepip. It must provide Bash and `/usr/bin/python3` with Linux pidfd bindings for supervision,
curl, tar/gzip/xz, sha256sum, findmnt (root-filesystem UUID available), timeout,
setsid, rsync, Git >=2.37, C/C++ compilers, make, NVIDIA tools, strace, unshare,
ip and jq. Missing bubblewrap or restricted unprivileged namespaces block D's
strict probe, not its standard installation. No tokens are needed on the machine.

| Stage | Expected time | Stop boundary |
|---|---:|---|
| Local preparation, before billing | 5–10 min; optional feature build 10–30 min | Missing published assets or feature provenance: do not rent yet |
| Setup: releases, SGLang, full pinned source | 15–30 min | No idle GPU, CUDA 13, disk UUID or free space: stop before installation |
| A: 0.1.12 Ready, stop, reboot, two starts, reapply | 10–20 min | Reconnect at most 10 min; Ready at most 10 min per start |
| A: state backup, local 0.2.1 Ready, stop, reboot, first start | 10–20 min | Any failed fixed-version first start: preserve evidence, stop later stages |
| Optional A adopted restart-parked wake (`--adopt`) | 20–40 min | Separate environment/LMCache installation or parked prerequisite failure: stop, no fabricated wake |
| B: the same local 0.2.1, preflight, chat, park/wake | 10–15 min | Stop on state mutation, wrong ownership result or failed serving |
| C: vLLM installation and four network-isolated arms | 20–35 min | Bound each arm; record actual failures, no dependency repair during an arm |
| Optional D: installer and negative rows | 20–40 min | Last, separate feature state; incomplete strict lock is explicitly blocked |
| Final collection and cleanup proof | 2–5 min | Failed evidence copy: retain remote evidence; no false cleanup claim |

I expect the core session in about **1.5–2.5 hours**, or **3–4 hours with optional
stages**. The whole rental has a **four-hour deadline and $20 cap**. At the
recommended rate the four-hour estimate leaves $6.80 below that cap.
I configure `auto_delete.date_threshold` and `spend_threshold: "20.00"` at
creation, independently of this workstation. The installed CLI's schema and
[create API](https://docs.shadeform.ai/api-reference/instances/instances-create)
document both triggers. Their scheduling latency/overshoot is not specified, so
I do not call this a proven exact financial ceiling.

The wrapper runs for the time remaining to that same absolute deadline; the
runner ends 600 seconds earlier for collection and cleanup (at most 13800 s).
Every remote stage also has a 45-minute bound. Ordinary SSH has 30 seconds;
reboot reconnect has ten minutes and an unexpected disconnect five minutes.
On success, failure, signal or deadline, the driver first quiesces its owned
worker, collects evidence and attempts its own cleanup. The wrapper then deletes
the instance regardless of the child's result. Shadeform
[stops billing once status becomes `deleting`](https://docs.shadeform.ai/api-reference/instances/instances-delete).
Provider auto-deletion still protects a powered-off or disconnected workstation.

## What is fixed before access arrives

I keep published 0.1.12 as the old side and retain published 0.2.0 assets as a
reference. **A's upgrade target and B both use 0.2.1 from local draft assets**,
not 0.2.0 and not an unreleased source build. I use
`--release-version 0.2.1 --local-assets "$ASSETS"` with the owner's release
directory, currently `/var/tmp/capyctl-webui/release-0.2.1`. The directory contains
`install.sh`, `SHA256SUMS` and `capyctl-0.2.1-linux-x86_64.tar.gz`; its companion
archive checksum is optional because the installer consumes `SHA256SUMS`.

The driver verifies both the installer and archive before remote contact, copies
them into a versioned private directory, and fingerprints all copied assets for
resume. The remote setup invokes the actual `install.sh` with
`CAPYCTL_INSTALL_BASE_URL=file://...` and private `PREFIX`; it verifies the outer
manifest, every archive member and the reported version. No token goes to the
machine. Omitting `--local-assets` selects published release downloads instead;
it does not silently treat a missing draft as published or substitute `main`.
If results precede publication, I label them **draft-asset qualification**, retain
the SHA-256/build information and compare them to the eventual published assets.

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

D uses engine installation merged into `main`, at the commit recorded once in
`feature-source-commit`, rather than a published runtime archive. Its private
state/config/home and source pin remain independent of E's release. The runner
and parser audit read that same pin. On this x86_64 workstation, with the
repository's pinned Rust and protoc already available, I build without changing
the active checkout and use only cached frontend dependencies:

```bash
set -euo pipefail
umask 022
FEATURE_COMMIT=$(cat scripts/live/rental/feature-source-commit)
FEATURE_ROOT=$(mktemp -d "$HOME/.cache/capyctl-agent-tmp/rental-build-${FEATURE_COMMIT:0:8}-XXXXXX")
FEATURE_BIN="$HOME/.cache/capyctl-agent-tmp/rental-prep/bin-${FEATURE_COMMIT:0:8}"
mkdir -p "$FEATURE_BIN"
mkdir -p "$FEATURE_ROOT/source"
git archive "$FEATURE_COMMIT" | tar -x -C "$FEATURE_ROOT/source"
(cd "$FEATURE_ROOT/source/web" && \
  CAPYCTL_BUILD_COMMIT="$FEATURE_COMMIT" npm ci --offline --no-audit --no-fund && \
  CAPYCTL_BUILD_COMMIT="$FEATURE_COMMIT" npm run build)
free -g
(
  cd "$FEATURE_ROOT/source"
  /usr/bin/flock 9
  while [ "$(awk '/MemAvailable:/ {print int($2 / 1048576)}' /proc/meminfo)" -lt 8 ]; do
    echo 'Waiting for at least 8 GiB available memory'
    sleep 15
  done
  export RUSTFLAGS="--remap-path-prefix=$HOME=/home/me" CAPYCTL_BUILD_COMMIT="$FEATURE_COMMIT"
  CARGO_BUILD_JOBS=4 CARGO_TARGET_DIR="$FEATURE_ROOT/build" \
    taskset -c 16-23 cargo build --release --locked -p capyctl-cli
) 9>/tmp/capyctl-ci-lane4.lock
cp "$FEATURE_ROOT/build/release/capyctl" "$FEATURE_BIN/capyctl"
printf '%s\n' "$FEATURE_COMMIT" >"$FEATURE_BIN/source-commit"
(cd "$FEATURE_BIN" && sha256sum capyctl >capyctl.sha256)
{ rustc -Vv; protoc --version; } >"$FEATURE_BIN/compiler.txt"
rm -rf -- "$FEATURE_ROOT/build"
```

I check its ELF interpreter/glibc requirements against the chosen Ubuntu image
before billing, retain the compiler version and binary SHA-256, and supply
`--install-binary "$FEATURE_BIN/capyctl"`. I never build Rust on the rental.
The pinned description is `install-description.json`. Its schema, build-env
names, exact interpreter, package/index and standard-mode limits must be checked
against that commit's configuration types and guide. A real local preview and
admission audit verify the interface before billing; a receipt is not GPU
qualification.

## Start, resume and cleanup

The owner has authorized the session; `--owner-confirmed` acknowledges that
record rather than requesting another authorization. I use the registered SSH
key named **`capyctl`**; a matching local private-key counterpart is present.
I do not use the managed key or download private key material. I resolve the
registered ID and local key path into shell variables without printing them.

```bash
set -euo pipefail
# Read-only key lookup; no key bytes or account identifiers printed.
KEY_INFO=$(shade ssh-keys list --agent-mode=false --no-interactive --output-format json |
  python3 -c 'import json,pathlib,sys
def walk(v):
 if isinstance(v,dict):
  yield v
  for x in v.values(): yield from walk(x)
 elif isinstance(v,list):
  for x in v: yield from walk(x)
k=next(v for v in walk(json.load(sys.stdin)) if v.get("name")=="capyctl")
public=k["public_key"].split()[:2]
matches=[p.with_suffix("") for p in (pathlib.Path.home()/".ssh").glob("*.pub")
         if p.read_text().split()[:2]==public and p.with_suffix("").is_file()]
assert len(matches)==1, "one matching local private-key counterpart required"
print(json.dumps({"id":k["id"],"path":str(matches[0])}))')
SSH_KEY_ID=$(printf '%s' "$KEY_INFO" | jq -r .id)
SSH_KEY=$(printf '%s' "$KEY_INFO" | jq -r .path)
unset KEY_INFO

# Prepare these now; DO NOT execute the creation block during preparation.
ASSETS=/var/tmp/capyctl-webui/release-0.2.1
OUT="$HOME/.cache/capyctl-agent-tmp/rental-session/results"
RUN_ID=$(date -u +%Y%m%dT%H%M%S)
scripts/live/rental/run.sh --dry-run --local-assets "$ASSETS" \
  --release-version 0.2.1 --reboot-mode guest

# Owner executes this block only when ready to rent; omit --dry-run then.
DEADLINE_EPOCH=$(($(date +%s) + 14400))
DELETE_AT=$(date -u -d "@$DEADLINE_EPOCH" +%Y-%m-%dT%H:%M:%SZ)
AUTO_DELETE=$(jq -cn --arg t "$DELETE_AT" \
  '{date_threshold:$t,spend_threshold:"20.00"}')
INSTANCE_UUID=$(shade instances create \
  --cloud scaleway --region paris-france-1 --shade-instance-type H100 \
  --shade-cloud true --rental-type on_demand \
  --os ubuntu24.04_cuda13.0_shade_os --name "capyctl-reboot-$RUN_ID" \
  --ssh-key-id "$SSH_KEY_ID" --auto-delete "$AUTO_DELETE" \
  --agent-mode=false --no-interactive --output-format json --jq .id --raw-output)

# Read-only readiness/connection lookup, bounded to ten minutes.
for ((n=0; n<120; n++)); do
  CONNECTION=$(shade instances get "$INSTANCE_UUID" --agent-mode=false \
    --no-interactive --output-format json --timeout 30s \
    --jq '{status,ip,ssh_user,ssh_port}')
  [ "$(printf '%s' "$CONNECTION" | jq -r .status)" != active ] || break
  sleep 5
done
[ "$(printf '%s' "$CONNECTION" | jq -r .status)" = active ] || {
  echo 'Provisioning did not become active; stop here and delete the rental'
  exit 1
}
SSH_TARGET=$(printf '%s' "$CONNECTION" | jq -r '"\(.ssh_user)@\(.ip)"')
SSH_PORT=$(printf '%s' "$CONNECTION" | jq -r '.ssh_port // 22')
unset CONNECTION
WRAPPER_SECONDS=$((DEADLINE_EPOCH - $(date +%s)))
RUNNER_SECONDS=$((WRAPPER_SECONDS - 600))
[ "$RUNNER_SECONDS" -gt 0 ] && [ "$RUNNER_SECONDS" -le 13800 ]
systemd-run --user --unit="capyctl-rental-$RUN_ID" --collect \
  --property=TimeoutStopSec=300 --working-directory="$PWD" --setenv=PATH="$PATH" \
  python3 scripts/live/shade_session.py --instance "$INSTANCE_UUID" \
  --out "$OUT" --max-seconds "$WRAPPER_SECONDS" -- \
  bash scripts/live/rental/run.sh --ssh "$SSH_TARGET" --ssh-port "$SSH_PORT" \
  --ssh-key "$SSH_KEY" --out "$OUT" --owner-confirmed --persistent-reboot \
  --release-version 0.2.1 --local-assets "$ASSETS" \
  --reboot-mode guest --instance "$INSTANCE_UUID" --max-seconds "$RUNNER_SECONDS"
# Optional arguments, selected on the first invocation:
# --adopt --install-binary "$HOME/.cache/capyctl-agent-tmp/rental-prep/bin-${FEATURE_COMMIT:0:8}/capyctl"
```

For a cheap image-only validation, I keep the same creation auto-delete guard
and deleting wrapper but run only the image probe:

```bash
python3 scripts/live/shade_session.py --instance "$INSTANCE_UUID" \
  --out "$OUT" --max-seconds 900 -- \
  bash scripts/live/rental/run.sh --ssh "$SSH_TARGET" --ssh-port "$SSH_PORT" \
  --ssh-key "$SSH_KEY" --out "$OUT" --owner-confirmed --probe-only
```

`--probe-only` waits for SSH, streams the complete read-only prerequisite check
over stdin and keeps `image-preflight.json` locally. It downloads, uploads,
installs and starts nothing; the wrapper still deletes the machine when it
exits. Namespace probes are disposable and change no host interfaces or policy.
The normal first invocation runs that same image check before creating its root.
I record cloud-init's hostname policy but never change it: only the unchanged
hostname guard after each real reboot establishes continuity.


I requery the offer and inspect the creation response's auto-delete configuration
before proceeding. Provisioning precedes the local wrapper, so the provider
deadline is already active during that wait. If provisioning fails, I do not
wait idle: the owner deletes that failed rental immediately; the independent
date/spend triggers remain the backstop. I have not executed that creation or
any lifecycle command. During preparation I tested create/restart **only with
the CLI's `--dry-run` and a fixture UUID**. Installed `systemd-run` has no dry-run
flag; I syntax-check the command instead of starting a service or the deleting
wrapper against a fictitious instance.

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

### A separate C/D continuation

After A and B have passed, I do not repeat them on another machine. `--only-cd`
creates a **different session on a different machine** from the one that produced
A and B: `mode: continuation-cd`, a fresh output directory and private root, and
only setup, C and optional D (D runs only with `--install-binary`; without it the
continuation is setup and C). It installs only the selected release, fresh
private engine environments and the pinned model; it neither copies old state
nor marks A/B completed. Its state, ledger rows and results say so plainly
(`session_scope`), and I retain the earlier results unchanged. The driver
rejects reuse of a full-session output directory.

The recorded aggregate spend is approximately **$8.89**, leaving at most
**$11.11** of the owner's **$20 total rental cap**. Before any continuation I
reconcile all receipts again. The new machine's spend trigger is **$11.00 or
less**, never more than the reconciled remaining allowance, with headroom, and its
absolute deletion deadline is **at most three hours from creation**, including
provisioning. At $3.30/hour three hours cost $9.90, below both. I never reset
the cumulative allowance to $20. This preparation does not authorize a rental.

```bash
# Owner executes this block only when ready to rent. SSH_KEY_ID and SSH_KEY come
# from the key lookup above. The deadline below is 2 h 50 min from creation.
ASSETS=/var/tmp/capyctl-webui/release-0.2.1
RUN_ID=$(date -u +%Y%m%dT%H%M%S)
OUT_NEW="$HOME/.cache/capyctl-agent-tmp/rental-session/results-cd-$RUN_ID"
FEATURE_COMMIT=$(cat scripts/live/rental/feature-source-commit)
FEATURE_BINARY="$HOME/.cache/capyctl-agent-tmp/rental-prep/bin-${FEATURE_COMMIT:0:8}/capyctl"
scripts/live/rental/run.sh --dry-run --only-cd --release-version 0.2.1 \
  --local-assets "$ASSETS" --install-binary "$FEATURE_BINARY"
# Must pass before the creation block; never bypass a failed audit.
python3 scripts/live/rental/install_audit.py --binary "$FEATURE_BINARY" \
  --out "$HOME/.cache/capyctl-agent-tmp/rental-prep/installer-local-audit.json" || exit 1
DEADLINE_EPOCH=$(($(date +%s) + 10200))
DELETE_AT=$(date -u -d "@$DEADLINE_EPOCH" +%Y-%m-%dT%H:%M:%SZ)
AUTO_DELETE=$(jq -cn --arg t "$DELETE_AT" \
  '{date_threshold:$t,spend_threshold:"11.00"}')
INSTANCE_UUID=$(shade instances create \
  --cloud scaleway --region paris-france-1 --shade-instance-type H100 \
  --shade-cloud true --rental-type on_demand \
  --os ubuntu24.04_cuda13.0_shade_os --name "capyctl-cd-$RUN_ID" \
  --ssh-key-id "$SSH_KEY_ID" --auto-delete "$AUTO_DELETE" \
  --agent-mode=false --no-interactive --output-format json --jq .id --raw-output)
# Connection lookup bounded to ten minutes, exactly as in the block above, then:
WRAPPER_SECONDS=$((DEADLINE_EPOCH - $(date +%s)))
RUNNER_SECONDS=$((WRAPPER_SECONDS - 600))
[ "$RUNNER_SECONDS" -gt 3600 ] || { echo 'too little time left; delete the rental'; exit 1; }
[ "$RUNNER_SECONDS" -le 8400 ] || RUNNER_SECONDS=8400
systemd-run --user --unit="capyctl-rental-cd-$RUN_ID" --collect \
  --property=TimeoutStopSec=300 --working-directory="$PWD" --setenv=PATH="$PATH" \
  python3 scripts/live/shade_session.py --instance "$INSTANCE_UUID" \
  --out "$OUT_NEW" --max-seconds "$WRAPPER_SECONDS" -- \
  bash scripts/live/rental/run.sh --ssh "$SSH_TARGET" --ssh-port "$SSH_PORT" \
  --ssh-key "$SSH_KEY" --out "$OUT_NEW" --owner-confirmed --only-cd \
  --release-version 0.2.1 --local-assets "$ASSETS" \
  --install-binary "$FEATURE_BINARY" --max-seconds "$RUNNER_SECONDS"
```

Drop `--install-binary` for setup and C only. Do not pass `--persistent-reboot`,
`--adopt` or `--reboot-mode`: the continuation never reboots. The runner is
bounded to 8400 seconds and the wrapper deletes the machine at the deadline.

A worker that dies, or a stage that is alive but changes nothing, stops the
session instead of waiting for the outer timeout:

- Every worker leaves a terminal marker with its exit status. A trapped signal
  or deadline records the real status; SIGKILL or host loss cannot be trapped,
  so the next `status` publishes **125** (outcome unknown, never an observed
  engine result) and keeps the process tree.
- The driver tells a dead worker (status 125 or any non-transport status:
  evidence collected, session stopped at once) from a lost transport
  (SSH exit 255 or timeout: five-minute wall-clock reconnect allowance).
- While a worker runs, the driver asks how long nothing under the private root
  (evidence, logs, downloads, package caches) has changed. More than **300 s**
  (600 s in setup) records the stage's process tree, collects evidence and stops;
  cleanup then quiesces the worker, whose handler records the interrupt.
  `RENTAL_STALL_SECONDS` (1-600) overrides the 300 s.
- Each C arm records its exit after one observation and bounded role shutdown.
  A completed arm gets at most five seconds for the tracer to finish before
  verified namespace cleanup ends traced leftovers; it does not wait for the
  900 s backstop. A status-checker error is `invalid`, never an engine failure.
  Outer worker caps: C 4800 s, D 4500 s, others 2700 s.

The continuation state and every ledger row identify a separate session and
machine; no A/B result is imported or called a resume.

### A separate D-only continuation

`--only-d --install-binary "$FEATURE_BINARY"` runs setup and D only. Setup
prepares the private CUDA toolkit, Python 3.12.12, lightweight model-download
tools and the pinned model. It does not install any published runtime release,
SGLang environment for C or vLLM environment. The actual SGLang installation
under test is still built by D. Optional sandbox checks that require an already
installed SGLang environment are recorded as blocked rather than preparing one.
Results identify a separate session and do not import A, B or C evidence.

Add `--with-harness-checks` to exercise Pi and omp against that same installed
engine while it is Ready, before stop and uninstall. Versions and the private
Node runtime are pinned in `harness-runtime.json`; the feature binary directory
must also supply the matching upstream `harness-check.py` and Node archive.
No system packages are changed. Each result waits for workstation export
acknowledgement before the next row proceeds; `row-exports.log` records copies.
Redacted client stdout/stderr and a per-harness role request-log snapshot are
exported before either success or failure advances to stop/uninstall.
For this harness session the cap is **$4**, provider trigger **$3.50**, and
deadline **90 minutes**. Older creation examples below do not raise that cap.

The D/harness target is **Vultr A100 80 GB in `newark-usa-1`**, with
**Ubuntu 24.04 / glibc 2.39**, an idle GPU and a driver supporting CUDA 13.0.
Read-only image preflight must pass before setup; the image toolkit label is
not proof of its driver version. No alternative GPU or image is silently
substituted. D-only continuation does not reboot. Provisioning remains outside
the runner.

The session spend trigger must be **at most $12**, and lower if necessary to
stay within the reconciled campaign budget. The creation example below retains
the more conservative $11 trigger; it is not permission to exceed the remaining
budget. Keep the two-hour absolute provider deadline and 5400-second runner cap.
Preparation does not create, restart, delete or connect to a rental.

Before renting, run the real local-role audit below. The ordinary audit checks
previews, both confirmation-digest spellings, refusal cases and cancelled
previews without starting a build. `--exercise-jobs` additionally confirms two
fresh plans, observes admitted jobs, requests uninstall while active, cancels
and verifies the uncharged terminal state, then previews and confirms removal
of the cancelled job's files. No engine is started. Every command's stdout,
stderr and exit status are retained.

The role has private state and loopback ports. It owns a new process session;
cleanup checks the role's child identity and each remaining session member's
start time before sending an individual signal. Temporary state is removed.
This checks the actual installer control flow, not GPU qualification or a full
engine installation. The driver repeats the ordinary audit before SSH.

Use the exact Python 3.12.12 interpreter for an unchanged-description audit.
If the selected local interpreter differs, the audit reports its real version
and the effective description hash rather than inventing interpreter facts.
Canonical `sha256:<lowercase hex>` digests and bare lowercase hex are accepted;
changed bytes and unknown valid digests must reach `confirmation_stale`.

The driver uses `--audit-memory 512MiB` for its non-executing local protocol
gate. That changes only the audit's private copy, alongside its recorded local
Python version; both original and effective description hashes are retained.
Both digest spellings must return `confirmation_stale` (exit 2). The option
cannot be combined with `--exercise-jobs`. This non-executing audit role sets
only its own system-memory free reserve to zero, so unrelated laptop tests do
not consume the protocol gate's headroom. The real rental description remains
at 12 GiB with its real role policy. This is not a remote-capacity qualification.

The description keeps wheel-only installation. It explicitly stages the
`cuda-tile==1.6.0rc5` CPython 3.12/x86_64 wheel from NVIDIA as a hashed install
prerequisite; its ordinary dependencies still resolve from PyPI. The NVIDIA
artifact URL, 353300-byte size and SHA-256 are visible in the preview's downloads.
PyPI provides only a source bootstrap for this exact dependency. Allowing that
bootstrap instead would run `wheel_stub.buildapi`, fetching NVIDIA's wheel
through an origin absent from the concrete download preview. Do not remove the
wheel-only restriction just to conceal that missing artifact.

Before another rental, complete dependency resolution locally with the actual
Python 3.12.12 and Ubuntu 24.04-compatible wheel tags, not merely admission and
early cancellation. Keep its full pip report and output. A control-flow audit
does not prove the package graph can resolve or install.

D retains each operation's `build.log`, `job.json`, `plan.json` and incomplete
or complete receipt under `install-jobs/` in the redacted export. Terminal
polling and exit cleanup snapshot them before uninstall; collection also
captures them if the worker exits without a terminal row. Failed rows include
the journal's exit status and a command inferred from available evidence.
When this feature build did not record enough to identify the command, the row
says so rather than treating the preview as an execution history. A product
diagnostic fix is required before further billing: status must identify the
failed step/command, termination status and retained log without leaking
credentials or private host paths.

Cancellation has its own one-minute polling budget, not the installation's
hour-long deadline.

```bash
FEATURE_COMMIT=$(cat scripts/live/rental/feature-source-commit)
FEATURE_BINARY="$HOME/.cache/capyctl-agent-tmp/rental-prep/bin-${FEATURE_COMMIT:0:8}/capyctl"
python3 scripts/live/rental/install_audit.py --binary "$FEATURE_BINARY" --audit-memory 512MiB \
  --out "$HOME/.cache/capyctl-agent-tmp/rental-prep/installer-local-audit.json" || exit 1
bash scripts/live/rental/run.sh --dry-run --only-d \
  --install-binary "$FEATURE_BINARY" --max-seconds 5400
# The parser check compiles the unchanged specification with explicit lexical
# target-Python facts. It starts no role, interpreter probe or installation.
PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=scripts/live/rental \
  RENTAL_CLI_BIN_FEATURE="$FEATURE_BINARY" \
  RENTAL_CLI_RESULTS="$HOME/.cache/capyctl-agent-tmp/rental-prep/installer-parser-audit.json" \
  python3 -m unittest test_cli.CatalogCoverage test_cli.RealParsers.test_feature
# Do not add --exercise-jobs to this offline gate: it admits real build jobs.

# Only after that audit passes, use the creation/key/connection steps above,
# with these guards set BEFORE creation: at most two hours including provisioning,
# at most $11 (and never more than the reconciled remaining budget).
DEADLINE_EPOCH=$(($(date +%s) + 7200))
DELETE_AT=$(date -u -d "@$DEADLINE_EPOCH" +%Y-%m-%dT%H:%M:%SZ)
AUTO_DELETE=$(jq -cn --arg t "$DELETE_AT" \
  '{date_threshold:$t,spend_threshold:"11.00"}')
# Perform the authorized creation with --auto-delete "$AUTO_DELETE" and bounded
# connection lookup above; then use its INSTANCE_UUID, SSH_TARGET/PORT and key.
RUN_ID=$(date -u +%Y%m%dT%H%M%S)
OUT_D="$HOME/.cache/capyctl-agent-tmp/rental-session/results-d-$RUN_ID"
WRAPPER_SECONDS=$((DEADLINE_EPOCH - $(date +%s)))
RUNNER_SECONDS=$((WRAPPER_SECONDS - 600))
[ "$RUNNER_SECONDS" -gt 0 ] || exit 1
[ "$RUNNER_SECONDS" -le 5400 ] || RUNNER_SECONDS=5400
systemd-run --user --unit="capyctl-rental-d-$RUN_ID" --collect \
  --property=TimeoutStopSec=300 --working-directory="$PWD" --setenv=PATH="$PATH" \
  python3 scripts/live/shade_session.py --instance "$INSTANCE_UUID" \
  --out "$OUT_D" --max-seconds "$WRAPPER_SECONDS" -- \
  bash scripts/live/rental/run.sh --ssh "$SSH_TARGET" --ssh-port "$SSH_PORT" \
  --ssh-key "$SSH_KEY" --out "$OUT_D" --owner-confirmed --only-d \
  --install-binary "$FEATURE_BINARY" --max-seconds "$RUNNER_SECONDS"
```

No `--persistent-reboot`, `--adopt` or local release archives are needed.
Allow roughly 20–40 minutes ($1.10–$2.20 at
$3.30/hour); installation resolution, downloads and compilation remain live
observations. The runner has a 90-minute cap and the independent deletion
deadline includes provisioning.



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
2. After reboot and identity checks, I wait for the telemetry barrier below
   before starting the role. I then verify the retained revision, fingerprint,
   inventory domains and current role log before issuing **one plain
   `start deployment rental-a --wait`**, without deploying again. I retain its
   exact exit, refusal code/message, JSON status and engine tail. I expect
   `sglang_startup_failed: placement_failed`, but record any other valid result.
3. I issue **one more plain Start**, still without reapplication. Whether it
   succeeds is an open question; I record the exact command and outcome, not
   the earlier assumption that a retry is a remedy.
4. Only now I capture the existing revision, apply the same document with that
   revision, start to Ready/chat, then stop deployment and role. If reapplication
   does not recover Ready, I stop rather than upgrade a broken baseline.
5. With the role stopped I tar state/config and record its hash before using
   0.2.1. Migration is forward-only: I never run 0.1.12 on migrated state. I
   validate/start the kept revision on 0.2.1, Ready/chat, stop and reboot again.
6. I repeat the same telemetry barrier and retained-revision guard, then run
   exactly one plain Start. I require Ready on that first valid attempt and
   retain status JSON (`--json` aliases `--format json`), inventory publication
   lines and placement evidence. If it fails, I retain
   `placement_mapping_missing`, `placement_digest_mismatch` or
   `placement_observation_failed` as emitted and stop; I do not retry/redeploy
   to hide the first result.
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

Before each core reboot I retain the stopped deployment's accepted revision,
effective fingerprint, read-only stored `host.device_inventory_digest`, card
identity and host inventory domains. I copy the stopped SQLite database and
sidecars privately; only the selected digest/revision evidence is exported,
not the database. After role startup I read the current stored digest through
a read-only SQLite connection without bypassing its live WAL.

After SSH first answers on the new boot, I require three consecutive prompt
readings from the role's absolute `nvidia-smi` executable with a cleared
environment and the same full query:

```text
--query-gpu=index,uuid,pci.bus_id,name,memory.total,memory.used,memory.free --format=csv,noheader,nounits
```

Each reading must finish in under three seconds, supply valid numeric total,
used and free memory, and match the preboot card identity/capacity. I bound the
wait to three minutes and record elapsed time since SSH answered. I do not
start the role before this barrier.

Before any plain Start I capture the new role's log, deployment inspect data,
stored inventory digest and host inventory. Each half gets its own
`memorydomains_same` row. The inventory must still report `gpu0` as a device
domain and `system` as a host domain. A changed accepted revision/fingerprint,
changed stored digest or masking warning (memory-shape change, generated policy
replacement or deployment re-sizing) makes the trial **invalid (MASKED)**,
not observed or passed. I stop before the plain Start and retain the evidence.

Before renting I also run the bundled parser audit on this workstation:

```bash
RENTAL_CLI_ASSETS="$HOME/.cache/capyctl-agent-tmp/rental-session/results/assets" \
RENTAL_CLI_BIN_FEATURE="$HOME/.cache/capyctl-agent-tmp/rental-prep/bin-${FEATURE_COMMIT:0:8}/capyctl" \
RENTAL_CLI_RESULTS="$OUT/cli-parser-results.json" \
  python3 -m unittest discover -s scripts/live/rental -p test_cli.py -v
```

The audit verifies local archives, uses disposable state/configuration paths,
and checks every catalogued argument shape against its release or feature
parser. It checks source coverage too, including cleanup and environment-array
variants. Missing binaries skip cleanly; it never downloads or contacts a role.
The JSON result retains binary hashes and validated argument vectors.

### B — the same 0.2.1 draft assets, then publication comparison

I use the same `--release-version` and verified local asset directory as A.
Before the first migration/start of that selected release I back up stopped
state. I snapshot every state-directory entry's content hash, inode, mode,
ownership, size, mtime and ctime before/after stopped-state preflight; atime is
excluded because observation itself may update it. I require accepted/unheld
with exit 0 and identical snapshots. Against the running role I require held
ownership (`controller_owned`, exit 6); I retain snapshots diagnostically but
do not confuse normal concurrent role writes with preflight mutation.
I register a separate `rental-sglang-b` profile from the same environment with
`engine add --deep-park enabled`, retaining its output. The old release's
registration can explicitly disable parking; I do not reuse that profile for
this row or change A's accepted configuration. I deploy `rental-b` with deep
parking, obtain Ready and an actual chat answer, park/wake, obtain another
answer, and capture text/JSON status before clean stop.

### C — #371, both engines with outbound networking denied

I use a full already-fetched local source and stopped serving role. Each engine
runs twice under the release binary, in its own disposable network namespace
with loopback up but no external interface: first without offline switches in
the role environment, then with `HF_HUB_OFFLINE=1` and
`TRANSFORMERS_OFFLINE=1` exported **before starting the role**. None is passed
through `engine add --env`: these names, CUDA_HOME, PATH and LD_* are reserved.
As in A/B, `engine add` detects inherited `CUDA_HOME` and records `cuda_home`;
CapyCTL constructs the engine's toolchain environment itself.

vLLM forwards the two role variables (`v0.2.1:crates/capyctl-adapters/src/vllm/initialize.rs:34-39,95-99`).
SGLang does **not** forward them: its protected renderer creates a closed
environment (`v0.2.1:crates/capyctl-adapters/src/sglang/args.rs:238-302`),
and its initializer adds toolchain, telemetry and protected launch settings,
not these switches (`sglang/initialize.rs:229-274`). The SGLang switched arm
retains this finding in its results row: switches requested on the host but not
forwarded to the engine by 0.2.1, so it cannot establish a genuine
with/without-switch comparison.
All four arms still run. A successful `start --wait` gets one fresh status
check and the authenticated canary, followed by a single stop and bounded
shutdown. The namespace runner sources the original script definitions,
preserving Python heredocs rather than printing shell functions into a new
script. strace follows role and engine descendants for `connect` attempts;
traces and engine tails separate loopback from outbound attempts. Raw send
arguments do not expose request buffers, but also do not decode unconnected
UDP destinations. The namespace guardian is reparented before strace starts.
I verify namespace isolation and GPU access; failure is blocked evidence, never
a successful offline startup. C does not touch host SSH networking.
I prefer an unprivileged user/network namespace. If Ubuntu's AppArmor policy
refuses it, passwordless sudo creates only the disposable network namespace,
raises its loopback and drops back to the original UID before tracing and
starting the engine. I do not relax AppArmor or any user-namespace sysctl.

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

Every negative row records expected versus observed output/status as pass or
fail and continues. A mismatch does not prevent later independent probes or
the real installation attempt. A failed real confirmation/build is recorded as
an installation failure and ends the stage. A bare-digest stale refusal alone
does not prove changed-input validation: it must be read alongside the local
audit's confirmation-protocol result.

I check user namespaces and exercise the pinned bubblewrap sandbox path only
when it is available. A stock image without bwrap and with
`kernel.apparmor_restrict_unprivileged_userns=1` records the exact blocked
confinement reason; I install no system package and change no policy. Standard
mode does not require that strict sandbox. **A full strict engine installation
also remains blocked until a complete valid strict artifact lock is available.**
The pinned branch requires a hash-locked Python interpreter as an uncompressed
POSIX tar over HTTPS, plus complete dependency artifacts; ordinary compressed
Python distributions are not accepted. I do not invent an artifact origin,
upload a Python archive or call a probe strict-install qualification. A–C and
D's standard-mode main row do not depend on it.

## Issue-comment templates — fill, review, do not auto-post

### #302

> I ran the retained-state reboot check on one rented x86_64 [GPU] with the
> CapyCTL [versions and published/draft asset SHA-256], SGLang [version/fingerprint] and Qwen3-0.6B at
> `c1899de289a04d12100db370d81485cdf75e47ca`. The same disk, state directory,
> kernel host name and GPU identity survived; boot IDs changed [evidence].
> On 0.1.12 the first plain Start returned [exit/code/message], the second
> plain Start returned [actual result], and only then reapplication returned
> [result]. On 0.2.1 [draft or published assets] the first plain Start after reboot returned [result], with
> no reapplication. The inventory publication/accepted revision/placement
> evidence is [paths/hashes]. Optional adopted restart-parked wake: [result or
> explicitly not run]. I did not test the originally reported machines or
> establish whether they rebooted or reapplied their documents. [Any remaining
> caveat/refusal]. CPU and Fake-engine tests are not qualification.

### #371

> I tested CapyCTL [version and draft/published asset SHA-256] on one rented x86_64 [GPU], with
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
for script in scripts/live/rental/*.sh; do bash -n "$script" || exit; done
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
