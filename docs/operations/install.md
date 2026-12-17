# Installing and operating Keystone as a service

This guide covers installing a release with `install.sh`, running each role
under systemd, upgrading, and rolling back. Keystone is one executable per OS and
architecture; each role runs in the foreground under a service manager.

Every setting Keystone reads, with its YAML field, flag and environment variable,
is listed in the [settings reference](configuration.md).

## Restart is not drain

Read this before anything else.

| Action | What happens to engines | Deployments |
|---|---|---|
| `systemctl stop` / `restart` of `keystone-host` or `keystone-standalone` | Keep running in their own process groups; the next start re-attaches them. | Kept. |
| `systemctl stop` / `restart` of `keystone-server` | Keep running on their hosts; the next start reconciles them. | Kept. |
| Host crash, `Restart=on-failure` restart | Keep running; re-attached. | Kept. |
| `keystone drain host <name>` (server running) | Stopped, with verified cleanup. | Kept, eligible for on-demand activation. |
| `keystone drain standalone` (standalone running) | Stopped, with verified cleanup. | Kept, eligible for on-demand activation. |
| `keystone delete deployment <id> --stop` | That deployment's engines stopped. | Deleted. |
| `keystone revoke host <name>` (the host role exits with code 14, not restarted) | Keep running, owned and charged; dispatch to them is closed. `join host --recover` re-proves them. | Kept. |

A signal (SIGTERM, SIGINT) to any role closes admission, lets admitted
requests finish within the role document's `shutdown.drain_timeout` (30 s by
default, 0 s to 600 s), cancels what is still streaming, and exits without
touching an engine. A second signal cuts
the wait short; engines are still retained.

The units therefore have no draining `ExecStop=`. To take engines down, drain
first, then stop the unit:

```bash
# Remote host: from the server, as the service user.
sudo -u keystone keystone drain host gpu-box
sudo systemctl stop keystone-host           # on gpu-box

# Standalone.
sudo -u keystone env KEYSTONE_STATE_DIR=/var/lib/keystone/standalone \
  keystone drain standalone
sudo systemctl stop keystone-standalone
```

`keystone drain host` of an offline host returns at once with `stops: "pending"`;
the Stops complete when the host reconnects within the drain window, and
`--wait` waits for them.

Do not use `systemctl kill` on the host or standalone unit: by default it
signals every process in the unit's cgroup, engines included.

### Why `KillMode=process`

Engines are launched into their own process groups, but they stay in the
unit's cgroup. systemd's default `KillMode=control-group`, and `mixed`, signal
every process in that cgroup on stop, which would kill every engine at each
restart and turn an ordinary restart into an unaccounted termination.
`KillMode=process` sends the stop signal, and the final SIGKILL if
`TimeoutStopSec=` expires, to the Keystone process only. systemd then logs that
processes remain in the stopped unit, which is expected. At system shutdown the
remaining engines are terminated with everything else; the host reconciles on
boot.

The server unit uses `KillMode=mixed`, because the server launches no engines.

Consequences of the engines sharing the host unit's cgroup:

- Resource limits on the unit apply to the engines: the units set
  `TasksMax=infinity`, `LimitNOFILE=1048576` and `LimitMEMLOCK=infinity`, and
  set no `MemoryMax=`. Do not add a memory limit in a drop-in without
  accounting for every engine's memory.
- `OOMPolicy=continue`: an engine the kernel OOM-kills does not stop the
  agent; the host observes the loss and reconciles it.

### `TimeoutStopSec` and `drain_timeout`

`TimeoutStopSec=90s` covers the default 30 s drain, the 2 s cancellation grace
and teardown. Keep `TimeoutStopSec` at least `drain_timeout + 60s`. When a role
document raises `shutdown.drain_timeout`, raise the unit's timeout with it:

```bash
sudo systemctl edit keystone-host
# [Service]
# TimeoutStopSec=11min        # for drain_timeout: "600s"
```

If the timeout expires, systemd kills the Keystone process only; engines survive,
as with any other restart.

### Exit codes and restarts

The units restart a role that fails (`Restart=on-failure`) except on exit
codes that restarting cannot heal (`RestartPreventExitStatus=`). The table
lists those codes, plus CLI exit codes an operator is likely to meet; the
"Units" column says which units, if any, refuse to restart on each.

| Exit | Meaning | Units | What heals it |
|---|---|---|---|
| 2 | Invalid configuration, including a standalone state directory started under another hostname (`host_name_changed`) | all | Fix the role document (`keystone validate config`); for `host_name_changed`, start under the hostname the message names (see "Running in a container"). |
| 3 | Unauthorized | all | Fix the identity or credentials. |
| 4 | Insufficient resources, including a GPU that cannot hold the deployment (`insufficient_device_memory`), no machine with enough identical GPUs (`insufficient_gpus`) or a GPU with no fresh reading (`device_unobserved`); a standalone or host role also exits 4 at start when its state or document declares a card and `nvidia-smi` gave no reading that shows one | none: a role that exits 4 is restarted | Free memory, use a smaller or quantized checkpoint, spread the model with the `topology` the message names, or wait for the GPU to be observed; for a role that refused to start, see "A card that is not ready at boot". |
| 5 | Unsupported, including state written by a newer Keystone (`store_from_newer_version`), and on GPUs `unsupported_gpu_topology`, `multi_gpu_unsupported`, `multi_gpu_mixed_devices`, `tensor_parallel_indivisible` and `host_backed_unavailable` | all | The newer binary or a restored backup (see "State and migrations"); for the GPU codes, see "Discrete NVIDIA GPUs". |
| 14 | The controller revoked this host (`host_revoked`) | host | Recovery under the same identity (below). |
| 15 | No allowed host is eligible for placement (`host_ineligible`) | none: a CLI command's exit (`start`), never a role's, so no unit lists it | Upgrade, undrain, reconnect or re-enroll the host the message names, then start again. |
| 16 | The path holds no `vllm`, `sglang` or `tensorfold` package and is no `llama-server` binary (`engine_not_found`) | none: `keystone engine` exits, never a role's | Name the venv, its `bin/vllm`, `bin/tensorfold` or its `bin/python3`, or a `llama-server` binary or its directory, or scan more with `keystone engine detect --path DIR`. |
| 17 | The package is not a supported engine, a `llama-server`'s version line does not parse, or `/etc/llama.cpp/config.ini` exists (`engine_unsupported`) | none | Register a vLLM, SGLang, TensorFold or llama.cpp installation; for llama.cpp, remove the system `config.ini`. |
| 18 | The version check failed or timed out; nothing is written (`engine_version_failed`) | none | Repair the installation until its version check succeeds and matches its package metadata, then add it again. |
| 19 | The profile name is taken (`profile_exists`) | none | Use `--name`, or remove the existing profile first. |
| 20 | Removal or replacement would affect the listed deployments (`profile_in_use`) | none | Stop them, or rerun with `--drain`. |
| 21 | The server refused the re-published document (`publish_rejected`); its reason follows | none | Fix what the reason names. The profile stays in `engines.yaml`, shown as not published. |
| 22 | A role is running but its control socket did not take or answer the request (`agent_unreachable`) | none | On `add`, `engines.yaml` is written and takes effect when the role restarts. On `remove` with no role listening, the profile is removed from `engines.yaml` (exit 0, `published: role_not_running`) and the role publishes the removal when it starts. If the message says the outcome is unknown (the role took the request, then closed the connection or did not answer in time), run `keystone engine list`, then `keystone engine remove` again; a retry resumes the same removal. |
| 23 | `engine add` without a path needs a terminal (`not_interactive`) | none | Name the installation, or run it at a terminal to pick one. |
| 24 | No allowed host publishes the deployment's runtime profile (`profile_not_published`); nothing was stored, and the message lists each host with the profiles it publishes | none: a CLI command's exit (`deploy`), never a role's | Register the profile on a host with `keystone engine add <path> --name <profile>`, then deploy again. A deployment is never re-resolved after `engine add`. |
| 25 | The deployment is still stopping (`still_stopping`): a `start` sent right after a `stop` arrived before the stop's cleanup was verified, or while Keystone was still confirming that a slow stop's engine exited; nothing was started | none: a CLI command's exit (`start`), never a role's | Retry in a moment, or run `keystone start deployment <name> --wait`, which waits for the stop to finish and then starts. |

**A revoked host (14).** After `keystone revoke host <name|id>`, the controller
answers the host's control session, over its mutual-TLS channel, that its
certificate is revoked. The host logs one line and exits with code 14 instead
of retrying:

```
error [host_revoked]: Host <host id> is revoked; its engines keep running. To recover the same identity, run `keystone invite host <host id> --recover --output FILE` on the server for a new recovery invitation, then `keystone join host --join-file FILE --recover` on this host, and start the host again
```

Its engines are neither stopped nor signalled, and its state directory and
journal are untouched. After `join host --recover` and
`systemctl start keystone-host`, the host reconnects under the same host id and
each engine is re-proven by a fresh probe, not relaunched. Only that exact,
authenticated answer from the controller stops the host: an unreachable or
restarting server, a version refusal and any other refusal keep it
reconnecting with its backoff. The standalone role has no enrolled host to
revoke and never exits with 14; the server unit does not either.

## Release contents

A release is one self-contained binary per architecture, published on GitHub
Releases with `install.sh`. It carries these assets:

| Asset | Holds |
|---|---|
| `keystone-<version>-linux-x86_64.tar.gz` | The x86-64 build. |
| `keystone-<version>-linux-aarch64.tar.gz` | The ARM64 build. |
| `install.sh` | The installer (POSIX `sh`). |
| `SHA256SUMS` | SHA-256 of every tarball and of `install.sh`. |

Each tarball holds one directory:

```text
keystone-<version>-linux-<arch>/
  bin/keystone                  stripped release binary: every role, the CLI and
                            keystone's Python runtime helpers (embedded)
  packaging/systemd/system/ system units
  packaging/systemd/user/   user units
  LICENSE                   Apache-2.0 license
  BUILDINFO                 version, commit, dirty flag, toolchain, source date,
                            embedded runtime manifest digest, and the glibc
                            versions the binary needs (glibc_required,
                            glibc_warns_below)
  SHA256SUMS                digest of every file in the directory
```

There is no `runtime/` directory in the release. Keystone's Python helpers (the
vLLM guard and entry, the SGLang entry and its modules, the capability
probes) are compiled into `bin/keystone` with a manifest of their SHA-256 digests, and each role that launches engines writes
them to its own state directory; see "The managed runtime directory".

Engines, engine Python environments, model weights and GPU drivers are not in
the release and are never installed by it. To install an engine yourself, see
[Install an engine](../guide/install-engines.md).

### The C library the binary needs

The binary links glibc dynamically and, from 0.3.0 on, is built on Ubuntu 22.04,
so it is built for **glibc 2.35 or newer**. Ubuntu 22.04 (glibc 2.35), Debian 12
(2.36), Ubuntu 24.04 (2.39) and Debian 13 (2.41) all meet that requirement;
musl systems such as Alpine do not, and there is no static build. Earlier 0.2.x
archives were built on Ubuntu 24.04 (glibc 2.39).

The number is not written down anywhere in the scripts. `packaging/release.sh`
reads it from the binary it built (the `GLIBC_<n>` entries of its version
references, `readelf -V`) and records two values in `BUILDINFO`:

- `glibc_required`: the highest version the dynamic loader insists on. Below
  it the binary does not start.
- `glibc_warns_below`: the highest version of any kind. Below it the binary
  still starts if `glibc_required` is met, but the loader prints
  ``weak version `GLIBC_<n>' not found`` on every start. This happens when a
  function from a newer glibc is referenced weakly.

The values depend on the architecture and on the build. In the published 0.2.1
archives the x86-64 binary has `glibc_required` 2.34 and `glibc_warns_below`
2.39 (Rust's standard library refers to the glibc 2.39 `pidfd_spawnp` weakly),
and the ARM64 binary needs 2.39 outright. The published 0.3.0 x86-64 archive
records 2.34 for both values. The reference stops a release for a
person to decide when it finds a `GLIBC_` version that is not a number, such as
`GLIBC_PRIVATE`. `scripts/verify-packaging.sh` reads the same references with
`objdump -p` and fails when `BUILDINFO` records anything else.

`install.sh` reads both values from `BUILDINFO` after it has verified and
unpacked the download and before it places any file, and compares them with
the machine's glibc (`getconf GNU_LIBC_VERSION`, then `ldd --version`):

| The machine | The installer |
|---|---|
| glibc older than `glibc_required`, or musl | Refuses with one sentence naming both versions, for example `this machine has glibc 2.31, and keystone <version> needs glibc 2.39 or newer; refusing to install`. Nothing is installed. |
| glibc from `glibc_required` up to below `glibc_warns_below` | Installs and warns that the loader will print the weak-version message on each start. This is not a supported setup. |
| glibc at or above `glibc_warns_below` | Installs. |
| Neither `getconf` nor `ldd` answers | Warns that it cannot tell, and installs. |

An archive whose `BUILDINFO` has no such field (0.2.1 and earlier) is not
checked against a guessed number, because no single number is right for both
architectures; the installer runs the downloaded binary once before placing
anything, and when that fails it says so and names the C library it found. A
`glibc_required` that is not a version stops the install, and so does an archive
whose `BUILDINFO` is missing, unreadable or not listed in the archive's
`SHA256SUMS`: every release has one, so its absence is never read as "no field".

### Building a release

`packaging/release.sh [OUT_DIR]` (default `dist/`) builds the tarball for the
machine it runs on, from a clean, committed tree: it builds with `--locked`,
runs `scripts/check-release-clean.sh` (no test engine may reach the shipped
binary), ships only files tracked by git, refuses untracked files under
`runtime/` (the build embeds every `runtime/*.py` it finds), and stamps
entries with the commit time so a rebuild of the same commit and toolchain
gives the same archive. It records the commit in `BUILDINFO` and in the
binary, where `keystone version` prints it (`-dirty` appended for a tree with
uncommitted changes); `keystone --version` prints `keystone <version>` only,
the line `install.sh` checks. It copies `install.sh` beside the tarball and writes
`SHA256SUMS`. Build on each architecture, gather the tarballs in one
directory and run `packaging/release.sh --sums DIR` there to write the
release's `SHA256SUMS`. `scripts/verify-packaging.sh` checks the units, the
tarball and the installer locally.

The published 0.3.0 x86-64 binary prints, for `keystone version` and for
`keystone version --json`:

```text
keystone 0.3.0
commit: 75da757cc6917613ba20fafd3bb86839d2003f89
```

```text
{"commit":"75da757cc6917613ba20fafd3bb86839d2003f89","name":"keystone","prerelease":false,"version":"0.3.0"}
```

A build whose version carries a pre-release suffix (a development build such
as `0.3.0-dev`, or a release candidate) reports `"prerelease": true` in JSON
and adds a third text line, `build: prerelease (not a published release)`.
The first two text lines stay the same.

Building needs stable Rust and the Protocol Buffers compiler `protoc` on
`PATH`, on ARM64 as on x86-64 (`sudo apt install protobuf-compiler`, or your
distribution's package). A build over non-interactive SSH must see the same
`PATH` as your login shell.

A release also embeds the [web UI](../guide/web-ui.md). Build it in `web/`
first, with Node 22, from the same commit: `npm ci && npm run build`.
`release.sh` refuses to package when `web/dist/index.html` is missing or was
built from another commit, and records the bundle's digest in `BUILDINFO`.
A development build without it serves a page saying the build has no web UI.

## Installing with install.sh

The project site serves the installer; each release also publishes a copy
beside its tarballs. It downloads the release from GitHub with `curl`.

```bash
# As yourself: ~/.local/bin/keystone (add ~/.local/bin to PATH).
curl -fsSL https://labs.shardio.ai/keystone/install.sh | sh

# A named release, and a user unit for a role (installed, not enabled).
curl -fsSL https://labs.shardio.ai/keystone/install.sh | sh -s -- --version <version> --systemd standalone

# For every user: /usr/local/bin/keystone and system units.
curl -fsSL https://labs.shardio.ai/keystone/install.sh | sudo sh -s -- --system --version <version> --systemd host
```

A downloaded copy takes the same options: `sh install.sh --version <version>`.

**Choosing a release.** `--version` is optional (for example
`--version v0.2.1`; the leading `v` is optional). GitHub's "latest release"
never resolves to a pre-release or a draft, so a release candidate is
installed only by naming it.

**Private repository.** The public download needs no credential. While the
repository is private, log in with `gh auth login` first, or export
`GITHUB_TOKEN` with read access, and fetch the installer itself the same way
(`gh release download <tag> -R <owner>/keystone -p install.sh`).

Without `--version` the latest published full release is installed; a draft
or a pre-release is installed only by naming it. The installer:

1. detects the OS (Linux) and architecture (`x86_64`, `aarch64`);
2. downloads the tarball and `SHA256SUMS` from the public download URL with
   `curl`; when `gh` is logged in it uses `gh release download`, and when
   `GITHUB_TOKEN` is set the GitHub API, which also work for a private
   repository (`KEYSTONE_INSTALL_BASE_URL` names a mirror directory, `https://` or
   `file://`, instead);
3. refuses to install unless the tarball's SHA-256 matches `SHA256SUMS`, every
   file in it matches the archive's own `SHA256SUMS`, the machine's glibc is
   not older than the archive's `BUILDINFO` says the binary needs (see "The C
   library the binary needs"), and the binary reports the requested version;
4. replaces `<prefix>/bin/keystone` atomically (a running role keeps its open
   executable) and keeps the units, `LICENSE` and `BUILDINFO` under
   `<prefix>/share/keystone/`;
5. with `--systemd <server|host|standalone>`, writes that role's unit to
   `~/.config/systemd/user/` (or `/etc/systemd/system/` with `--system`),
   pointed at the installed binary, and runs `systemctl daemon-reload`. It
   never enables or starts a unit, creates users or touches state, except
   that a user unit gets an empty `~/.local/state/keystone` (0700) if there is
   none (see "User services").

`sh install.sh --uninstall [--system]` removes the binary, `<prefix>/share/keystone`
and the units the installer wrote. State directories are kept.

To install from a downloaded tarball by hand instead:

```bash
V=x.y.z; A=$(uname -m)   # the version you downloaded
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf keystone-$V-linux-$A.tar.gz
(cd keystone-$V-linux-$A && sha256sum -c --quiet SHA256SUMS)
sudo install -m 0755 keystone-$V-linux-$A/bin/keystone /usr/local/bin/keystone
```

## Layout

| Path | Owner, mode | Holds |
|---|---|---|
| `/usr/local/bin/keystone` (`~/.local/bin/keystone`) | root (you), 0755 | The binary. |
| `/usr/local/share/keystone/` (`~/.local/share/keystone/`) | root (you), 0755 | Units, `LICENSE`, `BUILDINFO` of the installed release. |
| `/etc/keystone/<role>.yaml` | root:Keystone, 0640 | Role documents (operator configuration). |
| `/etc/keystone/<role>.env` | root:Keystone, 0640 | Optional environment for the unit. |
| `/var/lib/keystone/` | `keystone:keystone`, 0700 | State root (`StateDirectory=`); holds `server/`, `host/`, `standalone/`, `tmp/`. |
| `/var/lib/keystone/host/runtime/` | `keystone:keystone`, 0700 / files 0600 | The managed runtime directory of the host role (standalone: `/var/lib/keystone/standalone/runtime/`). Written by Keystone. |
| model store (`/srv/models`) | readable by `keystone` | Checkpoints. Read-only to the host unit by default. |

The state directory and every directory above it must be owned by root or the
user the role runs as, and must not be group- or world-writable. A role refuses
any other location with `unsafe controller lock path`, by design: another user
who can write there could replace the lock. Group-write refuses just like
world-write, the sticky bit is not an exemption, and nesting a private `0700`
child under `/tmp` or `/var/tmp` does not cure its writable ancestor. For a
temporary or test run, use a private directory under your home or service state
tree instead, such as `mkdir -m 700 ~/keystone-test` with
`--state-dir ~/keystone-test/state`.

### Startup ownership and duplicate starts

I stop the running role before replacing its binary or preparing its state for
an upgrade. Standalone now acquires the existing
`<state root>/server/controller.lock` before generating defaults or credentials,
opening or migrating SQLite, copying legacy registrations, refreshing runtime
helpers, probing configured installations, creating the sealing key or starting
a coordinator session. The server takes `<state_dir>/controller.lock` before
its default generation, identity preparation and discovery records. A host takes
`<state_dir>/identity/identity.lock` before registration migration, installation
probes and runtime preparation, creating a private identity directory and lock
when absent. A refused host start can leave these behind; its journal lock is unchanged.

On an already prepared root, a refused duplicate start leaves the state tree
unchanged. A genuinely new root needs one exception: after validating existing
protected ancestors, startup creates only the missing private directories needed
to hold the same lock and, when absent, its empty lock file. Standalone's winner
keeps its existing first-run root and server/database permission repairs, now
under the guard. Server keeps its existing strict permission requirements.
Protected ancestors above the repairable state root must still be safe.
Single-owner startup otherwise prepares the same files and sessions.

A directory whose own permissions prevent reaching or creating the lock is the
one permission repair that ownership-first startup cannot make. The refusal
names the directory and the exact `chmod u+x` (search) or `chmod u+w` (creation)
command. I run it and start again. 0.2.0 repaired these standalone modes before
ownership; no ordinary installation creates them. Other ordinary repairs are unchanged.

I never delete or recreate `controller.lock` to clear a stale owner, and I do
not hold that exact lock in an outer launcher that then starts Keystone: the
role's separate open would conflict. The lock is a non-blocking exclusive
advisory `flock`, not a PID marker. An empty file does not prove a live owner.
The kernel releases the flock when its process exits; the next start reuses the
same inode. The role keeps it until its SQLite connections have dropped,
including preparation failures and retained observation or management handles.

If startup crashes immediately after locking, before preparation, only the
minimal directories and lock file remain. Later preparation before SQLite opens
may already have generated configuration and credentials. If it fails after
generation but before starting a session, I keep those files and start again
after fixing the reported cause: startup reuses the credentials and does not
advance a session until preparation succeeds. New database files are created
0600 before SQLite opens them, including under a permissive umask. If an earlier
run left loose database or sidecar files, the next owner still tightens them
under the held lock before validation and SQLite's transactional recovery. None
of these windows needs a lock or identity replaced.

This is ownership of cooperating role startup, not a sandbox against the service
user or arbitrary SQLite and registration writers. A supervisor that prepares
registrations itself still serializes those writes with its own private outer
lock across preparation and the role lifetime. A separate compatibility preflight
does not reserve ownership or make an older store reader safe.

This change protects a losing start of the new binary. Older contenders,
including 0.1.12 and 0.2.0, retain their old pre-lock writes even when the new
winner locks early.
I upgrade every possible contender and stop the old role before an upgrade;
upgrading only one executable cannot repair another executable's ordering.

### The managed runtime directory

The engine imports Keystone's own Python from the runtime directory, so a module
another account can rewrite runs as the engine behind the controls it is meant
to guard. The binary therefore writes that directory
itself:

- **Where.** A host whose document does not name `runtime_dir` uses
  `<state_dir>/runtime`. Standalone uses `<state root>/runtime` unless
  `KEYSTONE_RUNTIME_DIR` is set. The server launches no engine and has none.
- **When.** `keystone init host` writes it; every `keystone start host` and
  `keystone start standalone` checks it before anything can launch.
- **How.** A 0700 directory owned by the service user, each module 0600,
  and a marker file `.keystone-managed-runtime` naming the embedded manifest. It
  is built in a sibling directory and renamed into place, so a launch never
  sees a partial tree.
- **Upgrade.** A binary with a different embedded manifest replaces the tree
  at start and logs `runtime directory ... refreshed`. Engines already running
  keep the modules they imported; the new ones apply to launches from then on.
- **Tampering.** A managed tree whose modules, modes or entries differ from
  the manifest (an edited module, a `__pycache__`, a loosened mode, a deleted
  file) is restored from the embedded copy at start, with a warning naming
  what differed (never contents).
- **Not Keystone's.** A directory at that path without the marker is refused, not
  overwritten: remove it, or name it as `runtime_dir`. A directory named by
  `runtime_dir` or `KEYSTONE_RUNTIME_DIR` is never written; Keystone only checks it.

Every launch still passes the integrity check: the directory, every subdirectory
and every `.py` module owned by the service user, nothing writable by other,
group write only through the owner's private group, no symlinks, nothing
importable besides `.py` source, and every ancestor of the SGLang entry owned
by root or the service user and not writable by others, on a canonical path.
A `runtime_dir` you maintain yourself must meet the same rule. Never run
`python` against a runtime directory without `-B`; the managed one is repaired
at the next start, one of your own is refused until the `__pycache__` is
removed.

State directories are stricter still: `state_dir`, its `identity`,
`observation` and `rendezvous` directories must be canonical paths, owned by
the service user, mode 0700, and every ancestor of the identity directory must
be owned by root or the service user with no group or other write at all
(`init` otherwise fails with "Role identity refused:" and names the path
and the check that failed, for example a parent other users can write, as
anywhere under `/tmp`). Keystone creates the directories
itself; do not place `/var/lib/keystone` behind a symlink or under a
group-writable directory.

## First installation (system service)

Run as root on each machine.

```bash
# Service user with a private group; its home is the state root, so engine
# caches under $HOME (triton, flashinfer, ...) land in private state.
useradd --system --user-group --home-dir /var/lib/keystone --shell /usr/sbin/nologin keystone
install -d -o keystone -g keystone -m 0700 /var/lib/keystone

# The binary and the role's unit (host shown; server and standalone alike).
sh install.sh --system --version <version> --systemd host
install -d -m 0750 -g keystone /etc/keystone
```

The service user also needs read access to the engine installations named in
the host document and to the model store, and access to the GPU device nodes
(on most NVIDIA installs they are world-accessible; otherwise add
`SupplementaryGroups=` in a drop-in). The units set `NoNewPrivileges=`, so a
setuid helper such as `nvidia-modprobe` cannot create missing device nodes from
inside the service; make sure the driver's device nodes exist at boot
(for example with `nvidia-persistenced`).

Services log one JSON object per line, because their output is not a
terminal. Read them as they come with `journalctl -u keystone-host -o cat`, or
pretty-printed with `journalctl -u keystone-host -o cat | jq`. For text in the
journal, add `--format text` to `ExecStart=` in a drop-in.

### Server

```bash
sudo -u keystone env KEYSTONE_STATE_DIR=/var/lib/keystone/server \
  keystone init server --output /var/lib/keystone/server/config/server.yaml
install -m 0640 -o root -g keystone /var/lib/keystone/server/config/server.yaml /etc/keystone/server.yaml
# Edit /etc/keystone/server.yaml: bootstrap and control listeners, enrollment
# addresses, shutdown.drain_timeout (see docs/examples/server.yaml).
keystone validate config --file /etc/keystone/server.yaml
systemctl enable --now keystone-server
```

`init` creates the server identity and credentials under the state directory
(owner-only); it prints file locations, never secrets. Client commands on the
server machine run as the service user and need no `--config`: the running
server records the document it was started with, and they use it (see
[Which role a command uses](configuration.md#which-role-a-command-uses)):

```bash
sudo -u keystone keystone list hosts
sudo -u keystone keystone invite host gpu-box --output gpu-box.join
```

### Host

```bash
sudo -u keystone env KEYSTONE_STATE_DIR=/var/lib/keystone/host \
  keystone init host --output /var/lib/keystone/host/config/host.yaml
install -m 0640 -o root -g keystone /var/lib/keystone/host/config/host.yaml /etc/keystone/host.yaml
# The generated document validates as written: its resource_policy is derived
# from this machine's memory and GPUs as standalone derives its own, and models
# live in ~/models of the service user (downloads in ~/models/sources) unless
# model_store names another directory (see "Models and downloads").
# Edit /etc/keystone/host.yaml for name, ingress (the address the server forwards
# inference to) and, if you like, the limits (see docs/examples/host.yaml).
# Leave runtime_dir out.
keystone validate config --file /etc/keystone/host.yaml

# Enroll with an invitation created on the server (`keystone invite host`).
sudo -u keystone keystone join host --join-file gpu-box.join --config /etc/keystone/host.yaml
systemctl enable --now keystone-host
```

`init host` prints the managed `runtime_dir` it wrote
(`/var/lib/keystone/host/runtime`). Name `runtime_dir` in the document only to run
from a directory you maintain yourself.

### Standalone

Without `--config`, `keystone start standalone` loads its role document from
`<KEYSTONE_STATE_DIR>/config/standalone.yaml`, generating it (and the protected
credentials) on first start, and writes the managed runtime to
`<KEYSTONE_STATE_DIR>/runtime`. Its engine installation comes from a flag, the
environment or the document's `host.local_engine` (see the
[settings reference](configuration.md#engine-installation)); with the
packaged unit the environment is simplest. Put it in
`/etc/keystone/standalone.env`:

```bash
# /etc/keystone/standalone.env (root:keystone 0640)
KEYSTONE_VLLM_BIN=/opt/vllm/bin/vllm
# Optional: models are in ~/models of the service user unless named here.
KEYSTONE_MODELS_ROOT=/srv/models
```

```bash
systemctl enable --now keystone-standalone
```

The unit sets `KEYSTONE_STATE_DIR=/var/lib/keystone/standalone` (any custom or
temporary state directory must also satisfy the ancestor safety rule in
[Layout](#layout); use a private home or service directory rather than `/tmp`
or `/var/tmp`). Operator commands must
use the same state directory (and the same `KEYSTONE_MANAGEMENT_ADDR`, if the unit
moves the management listener with the variable rather than the document): `sudo -u keystone env KEYSTONE_STATE_DIR=/var/lib/keystone/standalone keystone status deployment <id>`.
`KEYSTONE_RUNTIME_DIR` (development) makes standalone run from that directory
instead of the managed one.

#### A card that is not ready at boot

A role the service manager starts at boot can run before the NVIDIA driver
answers. At start the role reads `nvidia-smi` once to learn the machine's
memory shape (one `unified` domain, or a `system` domain plus one domain per
card). A reading that never came says nothing about the machine, and what the
role does about it depends on whether the state it uses already requires a
card. The decision is made under the controller lock before the role writes
anything else (its generated document, credentials, store migrations, managed
runtime), so a refused start leaves the state directory as the lock needs it:
the directories, their permissions and `controller.lock`. One case differs: if
the previous run did not stop cleanly and left a write-ahead log, the role has
to open the store to recover it, which writes. The decision is then made after
that recovery and any pending schema migration, still before the generated
policy is migrated or a deployment is re-sized, and a missing generated
document may have been written again by then. A store written by a newer
Keystone is refused as that (exit 5) before any GPU is considered.

| `nvidia-smi` | State requires a card (a stored generated policy with `gpuN` domains) | Nothing requires a card (first start, or a stored `unified` policy) |
|---|---|---|
| Answers with its GPUs | The answer decides. A changed shape (a card added, or an integrated GPU where a card was) replaces the generated policy once and re-sizes the deployments, with a notice (see "State and migrations"). | The answer decides, as above. |
| Not found (not in `/usr/bin`, `/bin` or the role's `PATH`) | Refused: `device_unobserved`, exit 4. | Starts at once on the `unified` domain, with no warning: a machine without NVIDIA hardware. |
| Found but this user cannot run it | Refused: `device_unobserved`, exit 4, without waiting. | Starts on the `unified` domain with a warning that names the failed reading. |
| Runs but fails, runs longer than 10 s, or prints nothing usable (this includes `No devices were found` with exit status 6 or 9) | Asked again every second for 30 s (at most about 40 s counting a try already running), then refused: `device_unobserved`, exit 4. | One try, then starts on the `unified` domain with a warning that names the failed reading. |

A refusal names the failed telemetry and says what to do; this attempt did not
replace the stored policy. The packaged units restart a role that exits 4
(`Restart=on-failure`; 4 is not in `RestartPreventExitStatus=`) after 5 s, so a
role refused because the card is not ready comes up by itself once it answers.
To find the cause, run `nvidia-smi` as the service user (`sudo -u keystone
nvidia-smi`) and check that the driver module is loaded.

The readings that justify the policy later in the same start (the check of the
stored policy, its publication) are taken when they are needed, never reused
from the boot reading: the generated policy accepts only a reading of the last
2 s. If the card answered at boot but does not answer then, the role refuses the
same way. When a migration was already needed and committed by that point, the
message says so.

A role that starts on the `unified` domain because the reading failed has not
decided that the machine has no card, and stores nothing that says so. Restart
it once `nvidia-smi` answers: a reading that shows a card then replaces the
generated policy, stopping the engines held under the old one with verified
cleanup first. One exception: if the device inventory was also unavailable at
that first start, the role saved its state under the name `standalone`, and the
later start, which finds the hostname, is refused `host_name_changed` (exit 2)
before any migration; see "Running in a container" for what that refusal asks.

Only an answer that shows the cards can change a stored policy that has `gpuN`
domains. Losing sight of the tool (a `PATH` that no longer holds it, a missing
execute permission) never does, and neither does `No devices were found`: a
card that has not come up prints it too. So the role does not migrate by itself
when the last card is removed on purpose, and nothing can state it in place: no
command changes a generated policy, no setting states the shape, and a role that
refused to start cannot be drained. To state the removal, stop the engines the
role left running (drain the role while it still runs, before the card is
removed), keep the old state directory as it is, and start the role on a new,
empty state directory (`KEYSTONE_STATE_DIR`); credentials and deployments are not
carried over, so apply the deployments again. A host is different: it states its
domains in its own document, which Keystone never rewrites, and an enrolled host's
server refuses a document whose domains differ from the ones it recorded
(`resource policy shape changed`, naming both). Removing the device domain from
the document is therefore not enough: either keep stating the recorded domains,
or drain the host and enrol it as a new host with a new name: the old name keeps
its recorded shape.

A host role whose document declares a device domain behaves alike: under its
identity lock, before it writes anything else, it asks again for the same 30 s
and then refuses with `device_unobserved` (exit 4, restarted by the unit),
including when `nvidia-smi` is not found or cannot be run. A reading that
answers is checked against the declaration (`device_policy_mismatch`, exit 2).
A host that declares no device domain takes one bounded reading of 3 s and is
otherwise unchanged. `keystone init host` asks the same way and refuses to write
a policy for an `nvidia-smi` that is installed but does not answer: a document
written from that guess would keep it.

**Unit ordering.** The packaged system units order themselves after
`network-online.target` only, and the user units declare no ordering (a user
manager cannot order against system units). No unit name for the driver is
common to every installation (a driver package may or may not ship a persistence
daemon unit), and the role waits and retries by itself where it matters, so the
units are not ordered after the driver and no ordering is required. If your
driver does run a persistence daemon as a system unit, a drop-in can order the
role after it to shorten the wait:

```ini
# systemctl edit keystone-standalone
[Unit]
After=nvidia-persistenced.service
```

`After=` on a unit that is not installed does nothing, and it does not start
the daemon. A user unit cannot order itself after a system unit.

#### Explicit standalone document

`keystone start standalone --config <file>` uses `<file>` as the role document
instead. A missing or invalid explicit file refuses the
start with exit code 2; it is never replaced by the generated default, and
nothing is written under `<KEYSTONE_STATE_DIR>/config`. On a state root that has
never served, the first start creates the protected credentials there, as a
first implicit start would; a state root that has served and lost its
credentials refuses instead.

Where each setting comes from, highest precedence first:

| Setting | Source |
|---|---|
| Role document | `--config <file>`, else `$KEYSTONE_CONFIG`, else `<state root>/config/standalone.yaml`, else generated there. |
| Registered engines (`engines.yaml`, `custom-engines.yaml`) | In the role's effective state directory. `keystone engine` and the running role use the same state-directory rule. |
| State root | `--state-dir`, else `KEYSTONE_STATE_DIR`, else the top-level `state_dir` of the document named by `--config` or `$KEYSTONE_CONFIG`, else `$XDG_STATE_HOME/keystone`, else `~/.local/state/keystone`. The document may state `server.state_dir` and `host.state_dir` only as `<state root>/server` and `<state root>/host` (relative paths resolve against the document's directory); any other value is refused. |
| Listener addresses | Inference: `--listen`, else `KEYSTONE_INFERENCE_ADDR`, else `server.listeners.inference.bind`, else `0.0.0.0:8443`. Management: `--management-listen`, else `KEYSTONE_MANAGEMENT_ADDR` (`KEYSTONE_STANDALONE_MANAGEMENT_ADDR` is still read, with a warning), else `server.listeners.management.bind`, else `127.0.0.1:7443`; loopback by default, with off-box access allowed by `--management-remote`, `KEYSTONE_MANAGEMENT_REMOTE` or `server.listeners.management.remote: true`. |
| Engine installation | `--vllm-bin` / `--sglang-bin` and the other engine flags, else `KEYSTONE_VLLM_BIN` / `KEYSTONE_SGLANG_BIN` and the other variables, else `host.local_engine`, `host.runtime_dir` and `host.resource_policy.endpoint_port_range`; plus engines registered with `keystone engine add`. See the [settings reference](configuration.md#engine-installation). |
| Models directory | `--models-root`, else `KEYSTONE_MODELS_ROOT`, else `host.model_store.path`, else `~/models` (created). See "Models and downloads". |
| Model downloads | `--model-sources` / `--model-sources-max`, else `KEYSTONE_MODEL_SOURCES` / `KEYSTONE_MODEL_SOURCES_MAX`, else `host.model_sources`, else allowed with a 500 GiB cap. |
| Any other setting of the document | `--set <path>=<value>`, else `KEYSTONE_SET__<PATH>`, else the document, else its default. `keystone config show` prints every effective value and where it came from. See the [settings reference](configuration.md#any-setting-by-its-path). |
| Drain bound, switching, observability | The role document in use. |

The packaged units start standalone without `--config`, so an upgrade that
reinstalls them never depends on a file the operator has not written. To keep
the document under `/etc/keystone` instead, write it (a generated one is a good
start), validate it, and override `ExecStart=` in a drop-in:

```bash
install -m 0640 -o root -g keystone /var/lib/keystone/standalone/config/standalone.yaml /etc/keystone/standalone.yaml
keystone validate config --file /etc/keystone/standalone.yaml
systemctl edit keystone-standalone
#   [Service]
#   ExecStart=
#   ExecStart=keystone start standalone --config /etc/keystone/standalone.yaml
systemctl restart keystone-standalone
```

### Models and downloads

Standalone and enrolled hosts resolve the same two settings by the same rule,
highest precedence first: the flag on `keystone start standalone` or
`keystone start host`, then the environment, then the YAML document (the host
document, or the `host:` block of the standalone document), then the default.

| Setting | Flag | Variable | YAML | Default |
|---|---|---|---|---|
| Models directory (relative model paths resolve here) | `--models-root <dir>` | `KEYSTONE_MODELS_ROOT` | `model_store.path` | `~/models` |
| Hugging Face and HTTP downloads | `--model-sources allowed\|disabled` | `KEYSTONE_MODEL_SOURCES` | `model_sources.huggingface`, `model_sources.http` | `allowed` |
| Cap on all downloaded models | `--model-sources-max <size>` | `KEYSTONE_MODEL_SOURCES_MAX` | `model_sources.max_bytes` | `500GiB` |
| Where downloads are kept | `--model-sources-path <dir>` | `KEYSTONE_MODEL_SOURCES_PATH` | `model_sources.path` | the models directory (`~/models/sources`) |
| Hugging Face endpoint | `--hf-endpoint <url>` | `KEYSTONE_HF_ENDPOINT`, else `HF_ENDPOINT` | `model_sources.huggingface_endpoint` | `https://huggingface.co` |
| Hugging Face token for a source that names none (never a flag) | | `KEYSTONE_HF_TOKEN`, else `HF_TOKEN` | `model_sources.huggingface_token_file` | none |

A deployment that names a pinned Hugging Face revision or an HTTP URL with its
SHA-256 is downloaded by the host it is placed on, into
`<downloads>/sources/...`, verified, and then started like a local checkpoint;
`deploy model --activate --wait` waits for the download. Before a byte is
written the host reserves the download's full size against the cap and against
the free space of the filesystem, keeping 1 GiB free; a download that does not
fit is refused (`too_large` or `insufficient_space`, shown by
`keystone status deployment`). A document that states `huggingface: disabled` (or
`denied`) keeps that kind off; `allowed_hosts` and `huggingface_endpoint` still
narrow where downloads may come from. The role writes the values it resolved
into the host document it publishes, so the server plans against exactly what
the host enforces. `keystone prune sources --host-config <host.yaml>` reclaims
downloads no deployment references.

New default models and download directories are created with mode 0755, and
downloaded files with mode 0644, subject to the process umask and default ACLs.
This permits read access where the operator allows it, but never group or other
write access. New source control files (locks, verification markers,
reservations and manifests) use mode 0600; source control directories
(`.keystone` and `partial`) use mode 0700 (SPEC §13.3).
These creation rules also apply to new downloads into an existing store.
These rules do not change permissions on existing model-source files or directories.
For private downloads, I restrict the models directory itself, for example
`chmod 0700 /home/me/models`, rather than changing downloaded files individually.

I run `keystone prune sources` as the account that manages the store, including
for a dry-run: it must read the private control files. A different account that
can read model weights can still be refused permission to inspect or prune the
store.
A role running under a different account cannot read a new store's private
control files or recognize those downloads as verified, so I give it its own
store for fetches instead (as was already necessary under the packaged units).

### User services

`packaging/systemd/user/` holds the same three roles for the per-user manager,
for a single operator account without a dedicated service user. They run
`~/.local/bin/keystone`, read `~/.config/keystone/<role>.yaml` and `<role>.env`, and
keep state, including the managed runtime directory, under
`~/.local/state/keystone`. Keystone creates missing state-root parents with mode
0700, including under umask 002. The ancestor rules above still apply to existing
directories: I remove group and other write access where needed
(`chmod go-w ~ ~/.local ~/.local/state`); Keystone does not repair existing
ancestors above its state root. The standalone user unit leaves
`KEYSTONE_STATE_DIR` unset, so it and your shell both use
`~/.local/state/keystone`.

```bash
sh install.sh --version <version> --systemd host
systemctl --user enable --now keystone-host
loginctl enable-linger "$USER"   # keep it running after logout
```

The state root must exist as a real directory before the unit first starts.
systemd 254 and later, finding `~/.local/state/keystone` missing while
`~/.config/keystone` (where the units read `<role>.yaml` and `<role>.env`)
exists, assumes its pre-254 layout and makes `~/.local/state/keystone` a symlink
to `~/.config/keystone` ("creating compatibility symlink" in the journal). State
would then land in the configuration directory, behind a symlink the roles'
identity rules refuse. `install.sh --systemd <role>` creates the empty
directory for you and warns if the link already exists; to repair a link,
stop the unit, `rm ~/.local/state/keystone` (the link only), move anything Keystone
wrote under `~/.config/keystone` back out, and reinstall. Observed with systemd
255.

User units carry no file-system sandboxing: `ProtectSystem=` and similar need
privileges the per-user manager lacks (systemd.exec(5)). Prefer the system
units on shared machines.

## Discrete NVIDIA GPUs

Keystone runs on machines whose GPU has its own memory (a GeForce, RTX or data
center card) as well as on unified-memory machines such as the GB10, where the
GPU and the CPU share one pool. The steps are the same on both; this section
covers what differs.

**Requirements.** The NVIDIA driver with `nvidia-smi` at `/usr/bin/nvidia-smi`
(or `/bin/nvidia-smi`), which every driver package installs, or else in a
directory on the role's `PATH` (see "Running in a container"). Keystone runs it
with a cleared environment and a 3 s bound to read each GPU's index, UUID, PCI
address and memory; it needs no other library. A machine that mixes an
integrated and a discrete GPU is refused at start (`unsupported_gpu_topology`,
exit 5).

**What standalone detects.** At start, standalone reads `nvidia-smi`. A GPU
that reports no memory of its own is integrated, and the machine keeps the
single `unified` domain. A machine with no `nvidia-smi` also keeps it. A reading
that never came is not read as a machine with no GPU: where the stored policy
already has `gpuN` domains the role waits and then refuses, and where nothing
requires a card it starts on the `unified` domain with a warning (see "A card
that is not ready at boot"). Otherwise it publishes two kinds of memory domain:

| Domain | Memory | Managed limit | Free reserve | Parked limit |
|---|---|---|---|---|
| `system` (`memory: distinct`) | host RAM | 50 % of RAM | 20 % of RAM | 25 % of RAM (host-KV 10 %) |
| `gpuN` (`memory: device`), one per GPU | the card | total − reserve | the larger of 1 GiB and 8 % of the card | the smaller of 8 GiB and 25 % of the card |

The `system` domain's managed limit, free reserve, parked limit and host-KV
limit are settings
(`host.resource_policy.memory.system`, see
[configuration](configuration.md#standalone-memory-limits)); on a GB10 they set
the single `unified` domain.

The reserve on the card leaves room for a desktop session on a workstation
GPU. Memory other programs already hold on the card lowers what Keystone sees as
available; it is never hidden. An enrolled host states the same shape in its
document ([`examples/host-discrete.yaml`](../examples/host-discrete.yaml)), and
the host refuses to start if a `device` domain does not match the GPU it
observes (`device_policy_mismatch`, exit 2).

**Both domains are charged.** Every deployment on a discrete GPU is charged on
the card (weights, KV cache, and the engine's CUDA context and graphs, 1.25 GiB
until measured) and in host RAM (the engine process itself, with a 4 GiB
steady floor and a loader-specific first-start estimate). A deployment that states no memory is sized from its checkpoint:
`weights × 1.10` plus a KV cache of `min(4 GiB, 25 % of the card's managed
limit)`. A vLLM deployment whose request Keystone sizes asks for at least 75 %
of the card, and vLLM is told `--gpu-memory-utilization 0.75` or the request's
share above it: vLLM 0.29 with CUDA graphs did not start a 4B model on a 16 GB
card below 0.75. The KV cache is always passed to vLLM in bytes, so the floor
does not size it; on a large card it holds far more than the model uses (the
request on a 96 GB card is 71.7 GiB). To take the floor off, state
`engine_config.memory.request` yourself, for example from the startup peak
Keystone measured on the card (`startup.measured` in `keystone status deployment
<name> --json`) less 1.25 GiB for the CUDA context. A request smaller than
the weights plus the KV cache is refused; the weights × 1.10 plus the KV
cache, as Keystone sizes it, leaves room for the engine's own memory. The card
is then charged that request and vLLM is told its share of the card, so
another model can start beside it. Below about
0.75 of a small card, check that the model still starts. With the floor and
the CUDA context, a vLLM deployment that states no
request needs a card of about 10 GiB or more. On a smaller card the host still
starts, and each such vLLM deployment is refused with
`insufficient_device_memory` and its numbers. A deployment that lists `resources:` itself must
name the `system` domain as well as the GPU's (`missing_system_allocation`
otherwise); leaving them out and letting Keystone derive them is the portable form.

**The first start's card and host RAM are separate.** On the card, the first
start keeps the memory request plus the CUDA context (the Ready figure), or
`memory.startup` plus the context when declared. A card never gets a solo
exception above its managed limit. `validate config --host` and status name
the card, charge and limit when it cannot fit.

In host RAM, vLLM eager loading estimates
`min(weights × 3.6, weights + 32 GiB)` per worker plus the engine overhead.
vLLM lazy/default and SGLang use `weights × 2.25` per
worker plus overhead until measured. Mapped safetensors can use much less,
but the automatic Python loaders also accept PyTorch checkpoints, so a
weight size alone is not a safe streaming discount. llama.cpp mmap keeps
the host floor; disabling mmap uses the 2.25 estimate in one process.
TensorFold keeps its required explicit resources.
These are conservative placeholders, replaced by measured
anonymous/shared host peaks, not a claim that every checkpoint holds a full
CPU copy. CPU parking backups are already charged and are not added again.
See [configuration](configuration.md#engine-installation) for the rules.

If that unmeasured system estimate exceeds the system managed limit but its
steady charge fits, the first start runs alone on the whole machine and
reserves the whole system limit until Ready. Current memory and the full
system free reserve still have to fit. This memory charge is not an OS cap:
a first run can still measure more than the limit. A measured peak above it
then refuses later starts with both numbers and the setting to raise.
For example, the reported 18.8 GB eager checkpoint whose host peak was
26.3 GiB is no longer first charged only 4 GiB under a 16 GiB limit: its
conservative estimate is 53.5 GiB, so it first reserves 16 GiB alone. A later
start needs its measured 26.3 GiB and names
`host.resource_policy.memory.system.managed_limit` if that limit remains
16 GiB. Plan RAM headroom before running such a model, not just VRAM.
On upgrade this changes an unmeasured discrete deployment's first-start
charge; measured deployments retain their peaks.

With another deployment running, even on another card, a plain `keystone start deployment <name>` refuses immediately with `startup_requires_empty_host` (exit 4): “The model's startup peak is unmeasured and exceeds the host's managed limit, so its first start needs an empty host; start it with --evict to release the other engines there”. It neither waits nor stops anything. Stop the other engines and retry, or use `keystone start deployment <name> --evict` to stop them through normal confirmed cleanup. An inference-triggered first activation uses normal switching to release them automatically. This is a once-per-model first-measurement requirement on that host: it lasts until an uncontended start has measured the peak; later starts use the measured charge and ordinary capacity rules.

If weights have not been sized yet, a loader-dependent first start is
refused with `checkpoint_digest_pending` until the host's stat walk finishes.
The full checkpoint hash may still be pending when the sized model starts.

**One GPU per model; Keystone picks it.** On a machine with several GPUs, each GPU
is its own domain. Keystone places a new instance on the GPU where it fits with the
most room, and when none has room it parks or stops models on the GPU where the
fewest need to go. A stopped instance returns to its last GPU when it fits
there. To pin a GPU, name it in the deployment:

```yaml
devices: [{id: gpu1}]
```

The claim takes the sharing the host states for that GPU; add
`sharing: exclusive` (or `shared`) to state it yourself.

`gpuN` is the driver's index at start (`nvidia-smi -L`). The engine is started
with only that GPU visible: `CUDA_VISIBLE_DEVICES` set to the GPU's UUID, or to
its index with `CUDA_DEVICE_ORDER=PCI_BUS_ID` when no UUID is known. A
deployment that names two GPUs without a `topology` is refused
(`multi_gpu_unsupported`, exit 5; the message names the `topology` to add). To
spread one model over machines, give it a `topology` and `placement.hosts`
([One model across machines](../guide/several-machines.md#one-model-across-machines)). An instance
started through a path that does not place it runs on the lowest-index GPU.

**One model across several GPUs.** A deployment with a `topology` and no
`placement.hosts` runs on that many GPUs of one machine
([One model on several GPUs](../guide/deploy.md#one-model-on-several-gpus)):

```yaml
topology: {tensor_parallel: 2}            # two GPUs; Keystone picks them
devices: [{id: gpu0}, {id: gpu1}]         # optional: exactly that many, to pin them
```

- The GPUs must be the same product with the same memory (within 64 MiB);
  pinned GPUs that differ are refused (`multi_gpu_mixed_devices`, exit 5), and a
  machine whose cards differ is not chosen. More GPUs than any allowed machine
  has is `insufficient_gpus` (exit 4). For vLLM and SGLang, `tensor_parallel`
  must divide the model's attention heads (`tensor_parallel_indivisible`,
  exit 5). A unified-memory machine, TensorFold and custom engines run one GPU
  per model (`multi_gpu_unsupported`), and `pipeline_parallel` on one machine is
  refused.
- **Placement.** Keystone tries every set of that many identical GPUs and takes
  the one whose fullest card still has the most room, then the lowest indices;
  a stopped instance returns to its last set when it fits. When no set has
  room, it parks or stops the fewest models across the cards of one set; a
  model on several GPUs that has to make room goes whole.
- **The charge per GPU.** Each card is charged one rank: its share of the
  weights (the checkpoint's layer weights divided by N, plus the parts every
  rank holds), its KV cache, the margin (share × 0.10), the CUDA context
  (1.25 GiB) and 1 GiB for the buffers the cards use to talk to each other.
  Host RAM's steady floor is 4 GiB plus 3 GiB for each card after the first;
  its first-start estimate also counts every eager loader's whole-checkpoint
  buffers, not only that rank's weight slice. These allowances are estimates
  until measured on a two-GPU machine. A measured startup peak is kept per number of GPUs, and the largest card
  of a start sets it for every card. `keystone validate config --host` prints
  the GPUs and the charge on each.
- **`topology: auto`.** Keystone takes the smallest number of identical GPUs
  whose per-GPU charge fits each card's managed limit (the cards' limits, not
  what is free now, so the same model on the same machine always gets the
  same number), keeps it until the model stops, and starts the engine exactly
  as for that `tensor_parallel`. `keystone status deployment` shows
  `TP auto (2)`; a later start that takes another number records the event
  `topology_auto_changed`. A stated `deep` or `host_backed`, or
  `lmcache: required`, keeps `auto` on one GPU for now.
- **What runs.** vLLM gets `--tensor-parallel-size N
  --distributed-executor-backend mp`, SGLang `tp_size` N, llama.cpp
  `--split-mode layer` with `--tensor-split` and `--main-gpu 0`, and
  `CUDA_VISIBLE_DEVICES` lists the cards' UUIDs in rank order. Each card's
  engine process is watched as part of the engine: if one exits, the whole
  model stops and reads `failed` (`engine_rank_exited`), and its memory stays
  charged on every card until all its processes are gone. A request with no
  first output within `groups.stall_timeout` makes Keystone probe the model
  once and stop it if the probe fails (`tp_stalled`).
- **Listeners.** The cards' processes talk over sockets on `127.0.0.1` only,
  without authentication, so another user of the same machine could reach
  them, as with any engine API on loopback; status shows
  `collectives: loopback`. After every start, and whenever the machine checks
  the model again, Keystone lists the TCP listeners of the model's processes
  and stops it if one listens on any other address
  (`engine_listener_exposed`).
- **Parking.** A model on several GPUs is `restart_only` for now; a stated
  `deep` or `host_backed` is refused (`capability_missing:deep_park`). vLLM
  and SGLang parking on several cards is built and is turned on per engine once
  it passes on a two-GPU machine. LMCache is off for it under `lmcache: auto`
  (`multi_gpu_unqualified`), and runs uncertified under `lmcache: required`.
- **Enrolled hosts.** Both the server and the host need this release: the host
  declares the capability `local_tensor_parallel`, and the server never sends
  a model on several GPUs to a host that does not
  (`host_capability_missing:local_tensor_parallel`).

**Residency tiers.** A deployment parks in one of three ways (its
`residency`):

| Tier | Park | Wake | Host RAM while parked |
|---|---|---|---|
| `host_backed` | the weights are copied to pinned host RAM | copied back to the card | the weights copy |
| `deep` | the weights are dropped | reloaded from disk | the engine process only |
| `restart_only` | never parks: the engine is stopped | a cold start | none |

`host_backed` is the default on a discrete GPU, because a wake from host RAM is
several times faster than a reload from disk. Keystone chooses it when the copy
plus the engine process fits the `system` domain's parked limit, and `deep`
otherwise (also while a downloaded model's size is not known yet);
`restart_only` when the engine's deep parking is off. The copy is charged in
host RAM at 1.5 times the weights (pinned memory is rounded up; vLLM 0.29
measured 1.37 times), for the engine's whole life: SGLang keeps its backup,
and vLLM keeps the pinned memory after a wake. When a model must make room and
its copy no longer fits in host RAM (or a `deep` model's parked residue no
longer fits on the card beside the model being started), it is stopped rather
than parked, and the switch record says `released: stopped (no room to park)`; a park the switch
planned that host memory cannot take when it is sent (other programs hold the
RAM) is refused and the model is stopped instead. An engine build without parking support
refuses a `host_backed` or `deep` launch with `capability_missing:deep_park`,
and so does an SGLang ModelOpt (NVFP4) checkpoint: its wake is not proven yet,
so choose `restart_only` for it. On a unified machine `host_backed` is refused
(`host_backed_unavailable`, exit 5): the copy would come out of the same
memory it is supposed to free.

**`insufficient_device_memory`** (exit 4) means the GPU cannot hold the
deployment's card allocation plus its reserve: at deploy, when the size Keystone
derived from the checkpoint is larger than the card's managed limit, or at
launch, when the card has less free memory than the allocation needs (another
program may be holding it). Use a smaller or quantized checkpoint, a smaller KV
cache, or free the card. **`device_unobserved`** (exit 4) means `nvidia-smi`
gave no fresh reading for that GPU; nothing new starts on it until it does, and
running models keep their accounting. A role whose state declares a card and
that cannot get a reading that shows it at start refuses to start with the same
code, and changes no stored policy or deployment.

An enrolled host with a discrete GPU needs this release on both the server
and the host. The host declares the capability `device_memory_domains`; the
server never places a deployment charged on a GPU's domain on a host that does
not, and reports `host_capability_missing:device_memory_domains` instead.
Unified-memory hosts need nothing new.

**The page cache on unified memory.** On a unified-memory machine (a GB10)
the kernel's page cache lives in the same pool as the GPU's memory. An engine
whose CUDA context is created while most of that memory is page cache can fail
with `CUDA error: out of memory` although `MemAvailable` is large, and
succeed when started again minutes later; NVIDIA's
[DGX Spark known issues](https://docs.nvidia.com/dgx/dgx-spark/known-issues.html)
give flushing the buffer cache as the workaround on unified memory. So right
before an engine starts there (a launch, or the wake of a `restart_only` model
parked beside its LMCache server, which starts a new engine), Keystone drops
the cached pages of that model's checkpoint files, which its own reads to
verify the checkpoint, or earlier reads and engine loads, may have filled:
`posix_fadvise(POSIX_FADV_DONTNEED)` on each file. It needs no privileges and
leaves the rest of the page cache, and pages another running engine has
mapped, alone. It is best effort: when it fails, the host log has one
`checkpoint_page_cache_kept` line for the launch, naming the deployment and
the reason, and the engine starts anyway. Discrete GPUs are unchanged.

## Network access

The inference endpoint listens on `0.0.0.0:8443` and requires the API key.
[Network access](network-access.md) shows where the key is, how to narrow the
address to loopback or a Tailscale address, how to turn the key off (and why
not to), and how to put a TLS reverse proxy in front for the internet.

## Opening the web UI

A server or standalone role serves the [web UI](../guide/web-ui.md) at `/ui/`
on its management address. Sign a browser in from the machine, with the same
state directory as the role:

```bash
sudo -u keystone env KEYSTONE_STATE_DIR=/var/lib/keystone/standalone keystone open ui
```

It prints a one-time sign-in link and a QR code; the link works once, for 10
minutes. On the default loopback address only a browser on the machine can
use it. To reach the UI from a phone or laptop, allow the management listener
off the machine with `remote: true` and bind a Tailscale address, or keep it
on loopback behind `tailscale serve` with `public_address`
([network access](network-access.md#web-ui-off-the-machine)).

## Command output

Commands print text unless `--json` (or `--format json`) is given, whether or
not the output is a terminal. Commands that read records print an aligned
table: `list hosts`, `list deployments`, `list engines`, `status deployment`,
`engine list` and `engine detect`. Commands that change something (`deploy`,
`start`, `stop`, `drain`, `revoke`, `engine add`, ...) and `inspect`,
`validate` and `prune` print a short summary with key-value details. Hosts
appear by name (by id when they have none), memory in GiB and timeouts in
seconds. Nested detail (latency distributions, installation fingerprints,
development-control marks) is only in the JSON.

    $ keystone list engines
    HOST      PROFILE   ENGINE   VERSION   CUSTOM   DEEP PARK   STATE    DEPLOYMENTS
    gpu-box   vllm      vllm     0.31.0    no       enabled     online   -

Scripts pass `--json`: the command then prints its JSON result, the same
document earlier releases printed (indented on a terminal, one compact line when piped or redirected), and reports errors as JSON on stderr.
`--output json` is still accepted and means the same. `--format text` asks for
the default explicitly. The roles (`start server`, `start host`, `start
standalone`) print text on a terminal and one JSON object per line otherwise,
so the journal and log files are JSON. Exit codes do not depend on the
format.

## Registering engines

Keystone uses engines you install yourself. Register them on the machine that runs them:

    keystone engine detect [--path DIR]        # lists vLLM/SGLang/TensorFold environments and llama-server binaries; runs nothing
    keystone engine add ~/venvs/vllm           # or its bin/vllm, or bin/python3 for SGLang
    keystone engine add ~/llama.cpp/build/bin/llama-server   # llama.cpp: the binary or its directory
    keystone engine add ~/sglang/bin/python3 --name sglang-patched --drift refuse
    keystone engine list
    keystone engine remove vllm [--drain]
    keystone engine flags sglang               # which options and variables Keystone owns, reserves or gates; runs nothing
    keystone list engines                      # every host's engines on a server; this machine's on standalone

`detect` looks in PATH environments, conda, `~/venvs`, `~/.venv`,
`~/.virtualenvs`, uv and pipx tool environments, `/opt`, and any venv directly
in your home directory (for example `~/keystone-vllm-venv2`).

`engine add` runs the installation only after you name or pick it (a bounded
version check, the installation fingerprint and the deep-park probe), writes
the profile into `engines.yaml`, and asks the running role to publish it
without a restart. Keystone never rewrites `host.yaml` or `standalone.yaml`.
An SGLang installed in editable mode (`pip install -e`, as in the official
`lmsysorg/sglang` image) is refused before anything runs,
`installation_unsupported:editable`: Keystone loads SGLang from the
environment's `site-packages` without running `.pth` files, and such an
installation is reached only through one. Standalone refuses each launch of one
with the same code, whatever `security.installation_drift` says. An enrolled
host refuses it too when the server advertises `installation_unsupported`
(0.2.0). Toward a 0.1.x server it starts the engine as before, which fails at
once with `engine_import_failed`; the control session stays up. Reinstall SGLang without
`-e` ([Install an engine](../guide/install-engines.md#sglang-100-or-0523)).
`engines.yaml` and `custom-engines.yaml` live in the role's state directory,
not beside its configuration. The CLI and running
role resolve the same state directory. The first time a role or `keystone engine`
command of this release finds no engines file in its state directory but an
old one beside the named document (or in `~/.config/keystone` without one), it
copies it there, keeping its revision, owned by the state directory's user,
with mode 0600, and logs one line naming both files. The old file is never
moved or changed: another role with another state directory, or an older
release, may still read it. From then on this role reads only its copy, so
edits to the old file no longer reach it; delete the old file once nothing
else uses it. No manual upgrade step is needed. The role merges registered
profiles with its document at start; a profile name declared in both is
refused. Its first line records its revision (`# keystone-document-revision: N`).
The running role listens on `<state_dir>/control.sock` (mode 0600; only the
role's own user and root are served) for these commands. The CLI and the role's
host administration (including the web UI) write the files under the same lock.

`engine remove` removes only profiles `engine add` registered; one you wrote
into `host.yaml` stays yours to edit. It is refused while a deployment on this
machine uses the profile (`profile_in_use`); `--drain` stops those deployments
through the ordinary stop path first. The command asks the running role to
retire the profile, waits until the server confirms their stop evidence, then
rewrites `engines.yaml` without it and asks the role to publish the removal.
With no role running (no control socket, or a stale one nobody listens on),
nothing runs on the profile, so the command removes it from `engines.yaml`
under the file's lock and exits 0 with `published: role_not_running`; the role
publishes the removal when it starts. If a removal is interrupted after
the confirmation (the command was killed, the connection dropped, or the
publication failed), the profile stays out of placement on that machine; run
`keystone engine remove <name>` again, which resumes the same removal and finishes
it.

A deployment naming a runtime profile that no allowed host publishes is refused
at `deploy` (`profile_not_published`), naming the profile and each host; run
`keystone engine add <path> --name <profile>` on a host, then deploy again.

An older Keystone that shares `engines.yaml` with a newer one may find a
profile for an engine it does not support (for example `llamacpp`, which
0.1.3 added). From 0.1.2 on, a role skips such a profile at start and
on reload, prints a warning that names the profile and its engine, and starts
with the rest; a deployment that names it is refused `profile_not_published`.
The file keeps the profile. Upgrade Keystone to use it, or remove it with
`keystone engine remove <name>`. Releases before 0.1.2 refuse to start
(`invalid_config` at `runtime_profiles.engine`); remove the profile with the
newer binary, or edit `engines.yaml`, before starting the older one.

In standalone, `KEYSTONE_VLLM_BIN` or `KEYSTONE_SGLANG_BIN` alone gives the profile
`local`; both give `local-vllm` and `local-sglang`. Profiles you add coexist
with them.

**CUDA toolkit and compile jobs.** Engines compile some GPU kernels the first
time they start. `keystone engine add` records the CUDA toolkit as the profile's
`cuda_home`: `CUDA_HOME` if it holds `bin/nvcc`, otherwise `/usr/local/cuda`
if that holds it. For the role's own installation (`--vllm-bin`,
`KEYSTONE_VLLM_BIN` or `local_engine`, on a host or standalone), state it with
`--cuda-home`, `KEYSTONE_CUDA_HOME` or `local_engine.cuda_home`; nothing is
detected for it. The engine then gets `<cuda_home>/bin` on its PATH and
`CUDA_HOME` set; vLLM uses FlashInfer only when `nvcc` is found. Without
`cuda_home`, the engine PATH has only the engine's own `bin` and the system
directories.

Each compile job can take up to about 10 GiB. Keystone sets `MAX_JOBS` to
`clamp(floor((availability − pool Ready charge − free reserve) / 11 GiB), 1, CPUs)`,
using free host memory at launch, bounded by cgroup-v2 headroom when readable,
and sets `FLASHINFER_NVCC_THREADS=1`. The pool Ready charge is the deployment's
Ready-phase allocation on the memory pool the compilers use: unified memory on
a GB10, or the single system (host RAM) domain on a discrete-GPU machine.
On a discrete GPU, device-memory allocations are not subtracted, but the
engine's host-RAM allocations are. The reserve is that pool's `free_reserve`
(20 % of memory by default in standalone,
[configuration](configuration.md#standalone-memory-limits)). Standalone uses the
current host policy at each launch, not the deployment's stored policy snapshot;
an enrolled host uses its approved host document.

With 117.9 GiB free, a 32 GiB Ready charge and a 24.2 GiB reserve, `MAX_JOBS`
is 5: the old rule, which held nothing back and budgeted 8 GiB a job, gave 10
and left 12.8 GiB free at the lowest point of a first start. With 117 GiB free,
a 95 GiB Ready charge and an 8 GiB reserve, `MAX_JOBS` is 1.
When availability or the reserve is unknown, and when little is left,
`MAX_JOBS` is 1 (never 0), and one job can still take about 10 GiB: the floor
does not guarantee that the reserve survives a build with too little memory.
Memory already promised to another start on the same pool but not yet resident
is not plumbed into this launch layer and is not subtracted, so do not start
two cold builds at once. The host log prints the chosen value and the arithmetic
behind it at every launch (available memory, pool Ready charge, free reserve,
remaining build budget, the 11 GiB per job and the CPU count).

Kernel builds count against the Initialize window. Fewer parallel jobs can
make a first compile exceed it, and the start fails at the deadline, not merely
becomes ready later. Set the deployment's `timeouts.initialize` or use
`--initialize-timeout`, and ensure `request_deadline` permits the longer window.
Already compiled kernels may remain cached for the next start, but cache reuse
is engine-dependent and is not guaranteed.

To choose other limits, put `MAX_JOBS` or `FLASHINFER_NVCC_THREADS` (positive
integers) in the profile's `env` or the deployment's `engine_config.env`.
An explicit `MAX_JOBS` bypasses the automatic memory budget, so use it only when
the host is known idle and sufficient memory remains for the pool Ready charge,
reserve and compile jobs. For example, `env: {MAX_JOBS: "4"}` caps the compilers
at four jobs: a 44 GiB budget at 11 GiB per job, versus about 40 GiB if all four
reach the largest measured job size of 9.9 GiB.

**With the system units, run `keystone engine` as root with the unit's
`--config`.** The host unit reads `/etc/keystone/host.yaml` and stores registered
engines in `/var/lib/keystone/host/engines.yaml` (and `custom-engines.yaml`).
`/etc/keystone` stays root-owned and read-only under `ProtectSystem=strict`.
Both units already grant write access to their state directory through
`StateDirectory=keystone`; no extra service write path is needed:

    sudo keystone engine add /opt/venvs/vllm --config /etc/keystone/host.yaml
    sudo keystone engine list --config /etc/keystone/host.yaml
    sudo keystone engine remove vllm --drain --config /etc/keystone/host.yaml

Run as root, the command keeps an existing `engines.yaml`'s owner and mode, and
creates a new one (and its lock) owned by the role's service user (the owner of
the host's `state_dir`, `keystone`), mode 0600, so the role can read and write it.
It talks to the role over `<state_dir>/control.sock`, which serves root as well
as the service user. Root also runs the named installation's version check and
deep-park probe, so name only an installation you trust. Keep `--config` here
so the command finds the host's document and its state directory rather than
root's own state. A named `--state-dir` overrides the document's directory.
The packaged standalone unit uses
`/var/lib/keystone/standalone/engines.yaml` and `custom-engines.yaml`:
`sudo -u keystone env KEYSTONE_STATE_DIR=/var/lib/keystone/standalone keystone engine add …`.
On upgrade, old engines files are migrated automatically, even when `/etc`
is read-only: the role keeps a private state-local copy and leaves the old
file for optional deletion. Later starts warn naming that unused old file.

`engine add` also works before any role has ever started — the first-run path
of adding an engine, then starting the role for the first time (standalone
refuses to start with no engine). It creates the state directory the role will
use (owner-only, mode 0700) if it does not exist yet, writes `engines.yaml`, and
exits 0 with `published: role_not_running` and the line `saved to
<engines.yaml> (revision N); start keystone (…) to use it`: no role is running (no
control socket, or a stale one nobody listens on), so the profile takes effect
at the role's first start. A second line names the control socket it tried.
A role started with another `--state-dir` or `--config` listens on another
socket, so it looks absent: restart it to publish the profile, and pass the
same option to `keystone engine` from then on. Only a role that is running but
does not take or answer the request exits 22 (`agent_unreachable`).

`--config` and `$KEYSTONE_CONFIG` may be relative: every command and role resolves
them against its working directory first, so `keystone engine add … --config
host.yaml` run beside `host.yaml` writes the `engines.yaml` next to it and asks
the running role to publish it.

### Registering a llama-server binary

llama.cpp is registered as a bare binary, not a Python environment. `detect`
finds an executable `llama-server` on `PATH`, in `~/llama.cpp/build*/bin`,
`/opt/*/bin`, `/usr/local/bin` and under `--path`, reads its version from a
`libllama.so.X.Y.Z` beside it (or in `<prefix>/lib`) and runs nothing; it follows
no link out of the directory it scans. `engine add` takes the binary or its
directory and refuses a symbolic link, naming its target. It then runs
`llama-server --version` under a bound (about a second on a CUDA build, which
initialises the GPU), reads `version: <v> (build <n>, commit <h>)` from
standard error and records `build_fingerprint: <v>+<h>` (the build number
depends on the clone and is dropped), `security.deep_park: disabled` and no
`cuda_home`. The installation fingerprint covers the binary and every
`lib*.so*` beside it (and in `<prefix>/lib` for `<prefix>/bin/llama-server`), so
rebuilding in place is installation drift. A machine with
`/etc/llama.cpp/config.ini` is refused before the binary runs
(`engine_unsupported`), and a launch on a machine where the file appeared later
is refused `engine_config_file`. `--deep-park enabled` is `capability_missing`.

The role's own llama.cpp is `local_engine.llamacpp`, `--llamacpp-bin` or
`KEYSTONE_LLAMACPP_BIN` ([Settings](configuration.md#engine-installation)).

Every launch runs llama-server on loopback with a closed environment: no
`HOME` and no `LLAMA_ARG_*` variable, with `XDG_CONFIG_HOME` and `LLAMA_CACHE`
pointed at empty private directories under `<state dir>/engines/llamacpp/`.
llama-server takes no key; it is reached only through Keystone's
inference endpoint.

## Engine logs and troubleshooting

Each launch has an owner-only (0600) log, `<state dir>/logs/<deployment
id>/<launch id>.log`, for every engine. It holds the engine's own output at the
engine's default level (info for SGLang, vLLM and TensorFold), redacted as it
is written:

- The engine's output goes through a small writer process (the `keystone`
  binary itself, in its own process group) before it reaches the file. The
  writer replaces the launch's own credentials wherever they appear (the
  engine and admin keys, an observation credential, any secret-named variable
  of the engine's environment), and, by rule, URL credentials (`user:pass@`),
  URL query strings and fragments (presigned URLs), secret-named assignments
  (`api_key=…`, `"password": …`, `Authorization: …`), Hugging Face tokens,
  bearer values and long credential-shaped runs. Each becomes `<redacted>`.
- The log rotates at 16 MiB to `<launch id>.log.1` and `.log.2`; older output
  is dropped, so one launch's log never exceeds 48 MiB.
- No engine Keystone knows logs prompts or completions: request logging stays
  off. SGLang runs with `log_requests` off and no crash dump folder; vLLM runs
  with `--no-enable-log-requests` and `--no-enable-log-outputs` on every
  launch, and both flags are reserved; llama.cpp's default verbosity prints no
  prompt or completion text; TensorFold has no request logging. Per-request
  lines carry the method, path and status only. A custom engine logs whatever
  its manifest's command makes it log; Keystone does not check its options
  ([custom engines](../guide/engines.md#what-keystone-cannot-promise)).
- With `engine_logs: memory` (standalone: `host.engine_logs: memory`), no log
  file is written. The writer keeps the last 4 MiB of the launch's redacted
  output in its own memory instead, and serves the management read and
  Keystone's launch-failure reasons from there. It keeps the buffer for 60
  seconds after the engine exits, then leaves, and the output is gone
  ([Settings](configuration.md#engine-logs),
  [Data retention](data-retention.md#engine-logs)).

Read the end of an instance's log through the management API, on the
management listener, with the admin token from the role's credentials file
([configuration](configuration.md)):

```bash
curl -H "Authorization: Bearer $ADMIN_TOKEN" \
  "http://<management listener>/management/v1/deployments/<id>/engine-log?instance=0&kib=64"
```

`kib` defaults to 64 and may be 1 to 256; `instance` (the index `status
deployment` shows) may be left out when the deployment has one instance. The
read names the instance's latest launch: the one it runs, or, when none runs,
the last one its current start made, such as a launch that failed before it
was ready (a host running an earlier Keystone answers `404` for that one). An
instance an operator stopped names no launch until it starts again. The
answer, `{deployment_id, instance, host_id, incarnation, kib, truncated, text,
read_at_ms}`, holds at most `kib` KiB of whole lines, redacted again on the way
out, and `truncated: true` when older output exists. The read continues into
`<launch id>.log.1` when the current file is short. Refusals: `400
invalid_request` (a bad query, or no `instance` for a deployment of several),
`404 not_found` (unknown deployment or instance, no launch, or no log: none
yet, or with `engine_logs: memory` more than 60 seconds after the engine
exited), `403 forbidden` (a `--debug-engine-logs` log), `503
unsupported_capability` (`host_capability_missing:engine_log_tail`: the host
runs an older Keystone), `503 observation_stale` (the host is not connected),
`504 deadline_exceeded` (no answer within 15 seconds) and `429 queue_full`
(two reads already running). No answer carries a file path.

`--debug-engine-logs` on `keystone start host` or `keystone start standalone`
raises SGLang to debug level and writes every engine's full output to the log
directly, without the writer, for launches from then on. That output may
contain prompts and secrets, so the management API never serves it (it answers
that the log was written under `--debug-engine-logs`). It is a flag only: a
variable left in a unit file must not turn it on. For a unit, add it to
`ExecStart=` in a drop-in while you investigate, then remove it. A role whose
document sets `engine_logs: memory` refuses to start with the flag, since raw
files would defeat the setting.

- **A launch fails.** `keystone status deployment <name>` shows the reason in
  `LAST OPERATION` (for example `initialize failed (launch_failed)`); the
  instance's `LAST ERROR` column can still read `-`. `--format json` has the
  full record. A request for the deployment answers `activation_failed`, and
  each new request tries a fresh start. The engine log says why the engine
  exited, and the management read above returns it after the launch failed
  (with `engine_logs: memory`, for 60 seconds after the engine exited).
- **SGLang saver permission warning.** Before an SGLang park, Keystone checks
  that the engine's `torch_memory_saver` library is not writable by other
  accounts. When that cannot be proven (for example, a group-writable
  environment on a machine whose groups come from a directory service such as
  `sss`), Keystone parks anyway and writes one line to the engine log:
  `{"event":"keystone_saver_library_permissions","problem":"group_undetermined","action":"warned"}`.
  The line is only in the engine log. To clear it, remove group and other
  write permission from the engine's environment (`chmod -R go-w
  <environment>`); Keystone never
  changes engine files itself.
- **`config show` does not match a running role.** `keystone config show` reads
  the document, the environment of the shell it runs in and the `--set`
  options given to it. It does not ask the running role, so a role started
  with `--set`, a flag, or a unit's `.env` file shows those values only if you
  pass the same `--set` options or variables to `config show`.

## Hardening in the units

The server unit takes the strict profile: read-only system, no home, private
`/tmp` and devices, no capabilities, `MemoryDenyWriteExecute=`, a
`@system-service` system-call filter.

The host and standalone units cannot: engines are their children and inherit
the sandbox. They set `NoNewPrivileges=`, `ProtectSystem=strict`,
`ProtectHome=read-only`, kernel and control-group protections, no
capabilities, and `UMask=0077`. They deliberately omit:

- `PrivateDevices=`, `DeviceAllow=` and `ProtectClock=` (the last implies a
  device allow-list), which would hide `/dev/nvidia*`;
- `MemoryDenyWriteExecute=` and `SystemCallFilter=`, which break Python, CUDA
  and JIT compilers;
- `PrivateTmp=`: with `KillMode=process` engines outlive a stop, and systemd
  removes a unit's private `/tmp` when the unit stops, underneath running
  engines; the restarted host would also see a different `/tmp` than the
  engines it re-attaches. Instead `TMPDIR=/var/lib/keystone/tmp` keeps temporary
  files private, and `/tmp`, `/var/tmp` stay writable for engine code that
  ignores `TMPDIR`.

Writable paths are the state root and `/tmp`, `/var/tmp`. If a recipe must
write into the model store, add `ReadWritePaths=` for it in a drop-in. These
restrictions may need loosening for some engine builds; if an engine fails to
start under the unit but starts by hand, check these first.

## Running in a container

A host or standalone role can run as the main process of a container. Keystone
publishes no image: build one from a base that carries the NVIDIA user-space
tools your engine needs, add the `keystone` binary and the engine virtual
environments, and start the role in the foreground. Run live on a GB10
(unified memory, CUDA 13.0) with Docker 29 and CDI, on 2026-10-20: a
standalone role as an unprivileged user (`--user 1000:1000`, `--cap-drop ALL`,
`--security-opt no-new-privileges`, the container's own `/proc`, cgroup v2)
started, parked, woke and stopped a llama.cpp decision model, SGLang 0.5.22
and vLLM 0.31.0, with the engines' virtual environments, CUDA and the models
bind-mounted read-only at their host paths. Run live on a discrete GPU (an
RTX 4090 Laptop GPU, 16 GiB) with Docker 29 and CDI, on 2026-10-21, the same
way with the 0.1.6 release binary: vLLM 0.31.0 started, parked, woke and
stopped, and TensorFold 0.6.6 started and stopped.

**Per-process GPU memory.** The NVIDIA driver reports each compute process to
`nvidia-smi` inside the container by its PID in the container's namespace, the
same PID the container's `/proc` shows, on unified memory and on a discrete
card alike (on the GB10, an SGLang scheduler that was PID 3226640 on the host
was PID 780 inside, with the same 14873 MiB in both; on the laptop card, a
vLLM engine that was PID 1306164 on the host was PID 654 inside, with the same
11088 MiB ready and 1194 MiB parked in both). Keystone's per-process figures
therefore work in a container as on a host: the parked charge is measured, and
so is the startup peak. On a discrete card the startup peak is measured for
each memory domain apart: the card from the GPU memory the driver attributes
to the engine's processes, host RAM from their resident pages. Each domain's
estimate is replaced once it is measured, never below its steady charge, and
`keystone status deployment <name> --json` says which: `startup.device_provenance`
and `startup.host_provenance` are `measured` or the estimate's (`default`).

**Card sizing.** A discrete card's limits come from the card's total memory
as `nvidia-smi` reports it, not from the container's memory limit:
on the 16 GiB laptop card a managed limit of 14.71 GiB with an 8 % reserve,
and a vLLM launch sized as a share of the card (`--gpu-memory-utilization`
0.75), with or without `--memory`.

**GPUs.** Inject them with the NVIDIA Container Toolkit, either through CDI
(`--device nvidia.com/gpu=all` with Podman, or Docker with CDI enabled) or with
`docker run --gpus all`. Either injects the device nodes, the driver libraries
and `nvidia-smi`. Keystone looks for `nvidia-smi` at `/usr/bin/nvidia-smi`,
then `/bin/nvidia-smi`, then in each absolute directory on the role's `PATH`,
so an image that installs it elsewhere works when that directory is on
`PATH`. Each run is still bounded to 3 s, with a cleared environment, so the
NVIDIA libraries must be on the default library path (the toolkit's injection
registers them). Without `nvidia-smi` the role sees no GPU: a discrete card is
unobserved, and an SGLang deployment fails placement.

**Mounts.** The paths inside the container follow the same rules as on a
host (see "Layout"):

| Mount | Access | Notes |
|---|---|---|
| State root (`KEYSTONE_STATE_DIR`) | read-write | Must persist across container restarts (identity, journal, memory accounting, logs, the managed runtime). The directory and its ancestors must be owned by root or the role's user and not group- or world-writable: prepare a host directory with `install -d -m 0700 -o <uid> -g <gid>`, since a new named volume is root-owned. |
| Models directory (`KEYSTONE_MODELS_ROOT`) | read-only, or read-write when downloads are allowed | Downloads land in `<models>/sources` unless `KEYSTONE_MODEL_SOURCES_PATH` names another mount. |
| Engine virtual environments | read-only | Mount each at the path its profile or `KEYSTONE_*_BIN` names. Owned by root or the role's user, nothing writable by others. A virtual environment links to the interpreter it was made with (`<venv>/bin/python` → `/usr/bin/python3.12`), so the image must carry that interpreter at the same path, or the environment must be built inside the image. |
| `/dev/shm` | | Engines pass tensors through shared memory; give the container `--ipc=host` or a `--shm-size` of several GiB (Docker's default 64 MiB is too small). |

The image also needs `python3` on `PATH`: the device inventory an SGLang
deployment is placed by is collected at start by `python3` running Keystone's
runtime module; without it SGLang deployments fail placement.

Found in the live runs, four more things the image must carry:

- **The CUDA libraries on the loader's default path.** llama.cpp links
  `libcudart` and `libcublas`, and Keystone checks an engine's version with a
  cleared environment, so `LD_LIBRARY_PATH` does not reach it: with CUDA
  mounted but not in the loader cache, registering llama.cpp fails
  (`engine_version_failed`) and SGLang's processes fail to start. Add the
  directory to `/etc/ld.so.conf.d/` and run `ldconfig` while building the
  image (with the CUDA tree present, for example through a build-time bind
  mount). The legacy builder (Docker without `buildx`) has no build-time
  mounts: copy the CUDA shared libraries into a build stage at the mount path,
  run `ldconfig` there, and copy only `/etc/ld.so.cache` into the image. Link
  `/usr/local/cuda` to the mounted toolkit too: `keystone engine add` looks
  for CUDA there unless `CUDA_HOME` names another toolkit.
- **A C and C++ compiler.** vLLM and SGLang compile FlashInfer kernels at
  their first start; without `g++` (`cannot execute 'cc1plus'`) the engine
  exits before it is ready.
- **`ninja` for TensorFold.** TensorFold builds CUDA extensions on its first
  start, and `keystone engine add` refuses a TensorFold environment when
  `ninja` is not on the engine's `PATH` (`toolchain_missing`). Install it in
  the image (`ninja-build` on Ubuntu) or into the environment.
- **The interpreter the environments link to.** An environment made with `uv`
  links to `~/.local/share/uv/python/...`; mount that directory read-only at
  the same path.

**Host name.** The standalone role names its host after the machine's
hostname, which for a container is the container's, and its state directory
belongs to that name. Docker gives each new container a new hostname, so
recreating the container (`docker rm` and `docker run`, or a new image) changes
it unless `--hostname` fixes it; a restart of the same container keeps it.
Started on existing state under another hostname, the role refuses to start
before it changes anything, exit 2:

```text
error [host_name_changed]: this state directory belongs to the standalone host `keystone`, but this machine's hostname is now `3f2a9c1d7b4e`, and Keystone names its host after the hostname. A container gets a new hostname each time it is created: run it with `docker run --hostname keystone`, or on a machine set the hostname back to `keystone`
```

Give the container a fixed hostname from its first start, and keep it in
every `docker run` that reuses the state directory (`--hostname keystone` in
the example below). There is no setting that names the host instead. On
state already created under a generated hostname, recreate the container with
`--hostname` set to the name the message gives. A role that observes no
NVIDIA device inventory (no NVIDIA GPU visible, or no `python3`) names its
host `standalone` instead of the hostname, so the hostname does not matter
to it.

**User and capabilities.** Run the role as the user that owns the state
directory (`--user <uid>:<gid>`), or as root. It needs no added capabilities
and no privileged mode: it signals only its own engines, and making itself a
child subreaper needs no privilege.

**`--init` is not required.** At start a host or standalone role makes itself a
child subreaper, so the processes its engines leave behind are handed to it,
and it reaps them; as PID 1 of a container without an init it reaps every
orphan there. A process it reaped reads gone, so a stop's verified cleanup
completes. An exited process whose parent is another live process that never
waits for it is reported (`... exited but its parent has not reaped it (a
zombie); ownership is retained`) rather than read as running. `--init`
(tini) still works and changes nothing: Keystone remains the reaper of its own
engines' processes. The role handles SIGTERM itself, as PID 1 too.

**Stopping.** Engines do not outlive the container: when the role exits the
container's PID namespace ends and the kernel kills every engine in it. Drain
first (`docker exec <container> keystone drain standalone`), then stop, with a
stop timeout above `shutdown.drain_timeout` (`docker stop -t 60`).

**`/proc`.** Use the container's own `/proc` as the runtime mounts it. Keystone
proves an engine's processes gone from `/proc`, so it refuses to observe
(and cleanup stays retained) when `/proc` is mounted with `hidepid=` (other
than `hidepid=0`) or `subset=`, when there is more than one `/proc` mount, or
when something is mounted over a `/proc/<pid>` path. The runtime's masking of
files such as `/proc/kcore` is fine. Do not bind-mount the host's `/proc`.

**Memory limits.** With cgroup v2, a container memory limit (`--memory`, or
any `memory.max` above the role's cgroup) bounds what the role observes: the
capacity is the smaller of the host's memory and the tightest `memory.max` of
its cgroup and every ancestor, and the available memory the smaller of
`MemAvailable` and that cgroup's limit minus its usage (its inactive page cache
counted as free, since the kernel reclaims it first). Standalone derives its
limits from that capacity, and on a unified-memory machine (GB10) the single
`unified` domain follows the same bound. At start the role says which cgroup
bounds its memory, and `keystone inspect host <name> --json` shows
`memory_source` on each host domain: `meminfo`, or `cgroup_v2:<cgroup>`. The
cgroup is named as systemd names it, a user service or template unit included
(`cgroup_v2:/user.slice/user-1000.slice/user@1000.service/…`, `\x2d` escapes
kept), up to 512 characters. cgroup v1 limits are not
read: on a v1 host the role warns at start (`memory_source`
`meminfo:cgroup_v1_unread`) and reads the whole machine, so state the limits in
the role document instead (see
[configuration](configuration.md#standalone-memory-limits)).
`meminfo:cgroup_v2_unreadable` means the role is in a v2 cgroup whose limits it
could not read under `/sys/fs/cgroup`. The JIT compile-job count (`MAX_JOBS`)
uses this same host-memory reading, including cgroup-v2 ancestor bounds and
reclaimable inactive page cache, less the deployment's Ready charge on unified
memory and the pool's free reserve. If the cgroup limits are unreadable, the shared reading falls back to
the machine's memory; set `MAX_JOBS` explicitly in a tightly limited container.

Measured live on the GB10 under Docker's private cgroup namespace (the role
sees its cgroup as `/`): without `--memory` the role reported `meminfo`; with
`--memory 100g` it reported `cgroup_v2:/`, a capacity of 102400 MiB, and said
so at start. On the laptop with the discrete card: without `--memory`,
`meminfo` and the machine's 61.2 GiB; with `--memory 24g`, `cgroup_v2:/`
and 24576 MiB of host RAM, while the card's domain stayed at the card's
16376 MiB.

A standalone role on a GB10, as an example:

```bash
install -d -m 0700 -o 1000 -g 1000 /srv/keystone-state
docker run -d --name keystone --hostname keystone --gpus all --ipc=host \
  --memory 100g --user 1000:1000 \
  -v /srv/keystone-state:/var/lib/keystone \
  -v /srv/models:/models:ro \
  -v /opt/vllm:/opt/vllm:ro \
  -e KEYSTONE_STATE_DIR=/var/lib/keystone \
  -e HOME=/var/lib/keystone \
  -e KEYSTONE_MODELS_ROOT=/models \
  -e KEYSTONE_MODEL_SOURCES=disabled \
  -e KEYSTONE_VLLM_BIN=/opt/vllm/bin/vllm \
  -p 8443:8443 \
  <image> keystone start standalone
docker exec keystone keystone list hosts
```

`HOME` points at the state root, as the service user's home does under systemd,
so the engines' caches (Triton, FlashInfer) land in persistent private state.
The management listener stays on the container's loopback; run client
commands with `docker exec` as above.

## Upgrade

A restart re-attaches running engines, so an upgrade does not need a drain.
The one exception is the first start of 0.1.0 on a discrete-GPU machine that
ran an earlier release: it stops that machine's engines once (see
"Upgrading to 0.1.0"). An upgrade from 0.2.x to 0.3.0 migrates the server
store and cannot be undone without a backup (see "Upgrading to 0.3.0").

**Order: the server first, then the hosts one at a time**. The
server judges each host's release against its own when the host connects:

| Host release, relative to the server | `compatibility` | What the server does |
|---|---|---|
| Same `major.minor` (any patch, pre-release or build) | `supported` | Everything. |
| One minor release behind (N-1) | `upgrade_recommended` | Everything; upgrade the host soon. |
| Older than N-1, another major, or no version | `upgrade_required` | Drain-only: stop, drain, revoke, probe and inspect only; no new placement, start, wake or park. |
| Newer than the server | `refused` | Refuses the session; the host logs "upgrade the server first" and retries. |

Upgrading the server first therefore never leaves a host refused: every host
is at worst drain-only until its own upgrade, and its Ready engines keep
serving. Hosts running a release that predates this policy report no version,
so after the first server upgrade to a release that has it they are
drain-only until they are upgraded too. Check the verdicts with
`keystone list hosts` (its `VERSION` and `COMPATIBILITY` columns; with
`--format json`, `server_version`, and per host `binary_version`,
`compatibility`, `compatibility_reason`); `keystone status deployment <id>
--format json` shows the same per allowed host. A host listing a `capabilities_missing` entry that a
launch needs is left out of placement; the operation it lacks is refused as
`host_capability_missing:<name>`.

Release rule: a change that affects the protocol or durable state ships only
in a minor (or major) release; a patch release never changes the protocol,
so patch releases of server and hosts mix freely.

```bash
systemctl stop keystone-host                       # engines keep serving

# Back up state (see "State and migrations").
tar -C /var/lib/keystone -czf /var/backups/keystone-host-$(date +%Y%m%d%H%M).tar.gz \
  --warning=no-file-ignored host

# Replace the binary (and refresh the installed unit).
sh install.sh --system --version 0.3.2 --systemd host
keystone validate config --file /etc/keystone/host.yaml

systemctl start keystone-host                      # re-attaches running engines
```

The start refreshes the managed runtime directory from the new binary and
logs `runtime directory ... refreshed`. A host whose document names its own
`runtime_dir` must update that directory itself. Do the same for the server
(first) and standalone roles. The skew policy above is the only compatibility
asserted between different releases of server and host.

Running engines imported the previous runtime helpers when they launched; the
new helpers apply to launches from the restart on. If a release's notes say
its helpers or the engine control contract changed incompatibly, drain the
host before upgrading instead.

I also replace or disable older copies used by supervisors and direct launches.
The early-lock fix uses the same lock location, inode and flock semantics as
older releases, but an old contender can still write before attempting it. I
never rely on the new winner to make an old duplicate start safe. The fix changes
no protocol, migration stamp, schema or durable session format.

After a restart, check that each deployment is back to its prior state
(`keystone status deployment <id>`). If one is not, read its status reason before
acting on it.

### Upgrading to 0.3.0

**Back up first: the store migration is one-way.** Releases 0.2.0 to 0.2.3
leave the server store at migration stamp 66. The first start of a 0.3.0
server or standalone role migrates it to stamp 70. No release migrates a store
back, and a 0.2.x binary refuses a stamp-70 store with
`store_from_newer_version` (exit 5). Going back to 0.2.x therefore needs the
old binary together with a backup taken before 0.3.0 first started (see
"Rollback" and "State and migrations"). The host journal's schema version is
the same in 0.2.3 and 0.3.0; back up each host's state all the same.

For a standalone system service:

```bash
systemctl stop keystone-standalone                 # engines keep running

# Back up state (see "State and migrations").
tar -C /var/lib/keystone -czf /var/backups/keystone-standalone-$(date +%Y%m%d%H%M).tar.gz \
  --warning=no-file-ignored standalone

# Replace the binary (and refresh the installed unit). State is not touched.
sh install.sh --system --version 0.3.0 --systemd standalone

# Inspect the stopped state with the new binary. Nothing is written.
sudo -u keystone keystone preflight --state-dir /var/lib/keystone/standalone --role standalone --json

systemctl start keystone-standalone                # migrates the store, re-attaches engines
```

With several machines, do the same for the server first (`keystone-server`,
`--role server` and the server's state directory), then for each host. A host
has no server store, so there is no preflight for it. The
[guide](../guide/install.md#upgrading-to-030) has the short form for a role
you run as yourself.

**Checking before the first start.** `keystone preflight --state-dir DIRECTORY
--role standalone --json` reads the stopped state without changing it
("Non-writing state preflight for a supervisor"). Its `binary` object is the
range the installed binary supports. The published 0.3.0 binary reports
(`... --json | jq -c .binary`):

```text
{"store_max":70,"store_min":0,"version":"0.3.0"}
```

For a 0.2.x store that was stopped normally, the report's verdict is
`accepted` (exit 0) with `store.stamp: 66`, `store.compatibility:
upgrade_needed` and `store.pending_migrations: 4`; no migration runs. If the
role is still running, the verdict is `retry` (exit 6) and `refusals` holds:

```text
[{"check":"ownership","code":"controller_owned","detail":"a kernel flock is held on the existing controller lock inode","exit":6}]
```

Stop the role and run the check again. Give preflight the same `--config`,
`--set` options and environment overrides the unit gives startup. An accepted
result does not predict that the migration succeeds or that there is enough
disk; the backup is still required.

**TensorRT-LLM is no longer built in.** A store with saved TensorRT-LLM
deployments still opens, the other deployments run, and the saved ones stay
readable and removable. Starting, switching to or activating one is refused
with `engine_unavailable_in_release:tensorrt_llm` (exit 5). Remove the
registered profile the message names with `keystone engine remove <name>`, or
edit the host document if the profile was written there, and select a
supported profile before starting the deployment again. `keystone engine list`
shows the registered profiles.

**The existing inference key keeps working.** It becomes the key named
`default`, and its file is not rewritten. 0.3.0 adds up to 16 named keys; see
[Named keys](network-access.md#named-keys), including what a restored backup
does to a revoked key.

**vLLM and SGLang always load models offline.** Every launch now sets
`HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1`, whatever the role's
environment says, so the local model directory must already hold every file
the model needs ([Offline model loading](configuration.md#offline-model-loading)).
A directory without a config file or a tokenizer file is refused before the
engine starts, with `source_incomplete:config`, `source_incomplete:tokenizer`
or, for a draft model, `source_incomplete:draft_config`. Add the file, deploy
the model again and start it
([what the source must hold](configuration.md#what-a-vllm-or-sglang-source-must-hold)).

**The binaries need glibc 2.35 or newer.** 0.3.0 is built on Ubuntu 22.04, so
Ubuntu 22.04 and Debian 12 run it; 0.2.x archives were built for glibc 2.39.
The installer checks the machine against the archive's `BUILDINFO` before it
places anything (see "The C library the binary needs").

The [0.3.0 release notes](release-notes-0.3.0.md) list what ran on real
engines before the release and what did not. CPU and Fake-engine tests are
not qualification.

### Upgrading to 0.1.0

Newly generated documents put the inference endpoint on all interfaces,
`0.0.0.0:8443`, with the API key required. Keystone never rewrites an existing
document: one an earlier release generated keeps `127.0.0.1:8443` until you
change it. To open it to the network, set `listeners.inference.bind` (under
`server:` in standalone) to `0.0.0.0:8443` or start with
`--listen 0.0.0.0:8443`.

To set the address, pick one:

- keep inference on the machine: `--listen 127.0.0.1:8443`, or
  `KEYSTONE_INFERENCE_ADDR=127.0.0.1:8443` in the unit's `.env` file, or
  `listeners.inference.bind: "127.0.0.1:8443"` in the document (under
  `server:` in standalone);
- limit it to your tailnet: the same, with the machine's Tailscale address
  (`tailscale ip -4`).

See [Network access](network-access.md) for the client key and a TLS reverse
proxy.

**Discrete GPUs: a one-time policy change and cold restart.** Earlier
releases described every machine as one unified memory pool. On a machine
with a discrete card, 0.1.0 derives a `system` domain (host RAM) and one
`gpuN` domain per card instead. For standalone, the first start of 0.1.0
replaces the resource policy it generated and prints:

```
this machine's memory shape changed, so the resource policy keystone generated for it was replaced (revision 2): domains [unified] are now [gpu0, system]; stopped with verified cleanup first: <deployments>
re-sized for this machine's resource policy: <deployments>
```

To make that change, the start stops the engines the earlier release
launched on this machine, waiting until each is proven gone, and accepts each
deployment again as a new revision sized for the card (so its `REVISION`
goes up by one). The deployments stay eligible for on-demand activation: the
next request for each starts it cold. A restart does not re-attach them this
one time. If an engine cannot be proven stopped in time, the start fails,
keeps the earlier accounting and says so; start it again to retry. A
deployment that cannot be sized for the card as written is named in the
notice and must be deployed again with a file for this machine. This runs
once; later starts re-attach as usual. Unified-memory machines are not
changed. An enrolled host states its domains in its own document, which Keystone
never rewrites; for a discrete card, write it in the shape of
[`examples/host-discrete.yaml`](../examples/host-discrete.yaml).

Two other defaults changed in 0.1.0 for every host and standalone:
Hugging Face and HTTP model downloads are allowed (500 GiB cap, see "Models and
downloads"), and relative model paths resolve under `~/models` unless the
document or `KEYSTONE_MODELS_ROOT` names a models directory. On a discrete GPU,
deployments that state no residency now default to `host_backed` (see
"Discrete NVIDIA GPUs").

## Rollback

```bash
systemctl stop keystone-host
sh install.sh --system --version <previous> --systemd host
systemctl start keystone-host
```

The previous binary rewrites the managed runtime directory with its own
embedded helpers at start. Rolling back the binary alone is safe only if the
newer release did not migrate the state store (see below). 0.3.0 does: going
from 0.3.0 back to 0.2.x also needs the backup taken before the upgrade (see
"Upgrading to 0.3.0").

## State and migrations

The server store is SQLite with forward-only migrations: a new release upgrades the store on
first start and no release migrates it back. An older binary refuses a store
a newer one migrated: the role exits with code 5 and error
`store_from_newer_version`, naming the store's schema version and the newest
one the binary supports, and applies no migrations. Startup preparation can
already have created directories or changed permissions or SQLite sidecars;
this is not the non-writing check below. The host journal is refused the
same way. The packaged units do not restart on exit code 5; the fix is the
newer binary or a restored backup. Releases before this guard did not refuse,
so rolling back to one of them runs silently against a schema it does not
know. So:

- Back up each role's state directory before an upgrade, with the role
  stopped (the tar above). Engines keep running meanwhile; the backup is
  consistent because Keystone is not writing.
- Roll back across a schema change only by restoring that backup together
  with the old binary. A restored store does not know about engines launched
  after the backup was taken; drain the affected hosts first (`keystone drain
  host`), then stop the role, restore, and start it.
- A restored store also brings back web UI sessions you revoked after the
  backup was taken. After a restore, select **Revoke all sessions** in the
  UI's **Settings**, then sign in again with `keystone open ui`.
- Never copy state between hosts or reuse a host's state under a different
  name: identities are bound to it. Losing a host's identity
  requires re-enrollment, not a copied directory.

Role documents under `/etc/keystone` are operator configuration; Keystone never
rewrites them, with one exception: the one-time inference listener update
described in "Upgrading to 0.1.0". Validate them with the new binary
(`keystone validate config`) before restarting.

### Non-writing state preflight for a supervisor

Before I replace a standalone root's engine registrations, I can inspect it
without starting a role:

```sh
keystone preflight --state-dir /home/me/.local/state/keystone --role standalone
keystone preflight --state-dir /home/me/.local/state/keystone --role standalone \
  --config /home/me/keystone/standalone.yaml --format json
keystone preflight --state-dir /home/me/.local/state/keystone-server --role server --json
```

Text is the default, including in a pipe; JSON is explicit. Both
formats start with an overall verdict: `accepted`, `refused`, `retry`,
`unavailable`, or `failed`. Refused predicts a startup refusal; failed means
preflight itself failed to complete an inspection. Accepted means the inspected
startup checks passed at that instant, not that a role is certain to finish starting.

Standalone inspects `<root>/server/srv.sqlite3` and
`<root>/server/controller.lock`; server uses those names directly under its
effective state directory. `--state-dir` is required; startup's normal
state-setting agreement rules still apply. Configuration selection follows
`--config`, then `KEYSTONE_CONFIG`, then the implicit role document. Relative
paths resolve lexically against the working directory without following
symbolic links. I supply the same `--set` options and environment overrides
that I will give startup. An absent implicit document is validated from its
real template in memory, without generating it. Start-only named flags such
as `--listen` are not preflight options; this check covers the document,
`--set`, and environment settings only.

I get the binary's supported store range, maximum migration stamp,
released-v59 lineage, compatibility and pending migration count. Older
supported state says “would migrate from N to M”; an absent store is `new`
with a null stamp, not an inspected empty schema. Newer stores and stamps at
least 59 missing `ui_sessions` or `ui_signin_links` retain
`store_from_newer_version` with different explanations. This checks lineage
markers, not full integrity. An invalid SQLite image is a store failure,
not an instruction to retry inspection.

I get startup's normalized-path, ancestor, symlink, ownership, mode and
link-count decisions, including whether the nearest existing ancestor
permits creation. Creation and permission-repair plans describe actions
startup reaches after its preceding checks pass; they are not repairs by
preflight. Standalone repairs its `server` subdirectory. Its outer root is
repairable only for first-run generation or credentials, so an already
prepared writable outer root remains unsafe. Server is strict even on an
implicit first start: an existing state root must already be private;
preflight does not promise to repair a 0755 server root. Current and legacy
registration paths are reported without reading or copying their contents.
The would-copy decision describes registration loading after the earlier
covered startup checks pass. An unneeded legacy copy is still `false` if
its presence is unknown; a server never copies registrations.

The command creates or changes no state contents, directory entries, modes,
owners, modification times, sidecars, temporary files, migrations, sessions,
secrets, registrations or runtime helpers, in the state tree or its parents.
It runs no engine/version probes and contacts no hosts. SQLite reads use an
enforced read-only VFS, fixed metadata queries and in-memory temporary
storage. Data reads first request `O_NOATIME`. When Linux refuses that flag
because the process does not own an otherwise readable file, I get an
ordinary read-only fallback and an explicit `inspection_atime_may_change`
notice. **Atime is excluded from the no-modification guarantee only for the
paths listed in `access.atime_may_have_changed`.** That fallback still cannot
write contents or create entries.

The no-atime filesystem boundary accepts ext2/3/4, XFS, Btrfs, tmpfs, ramfs
and F2FS. NFS, CIFS, FUSE, overlay and unrecognized filesystems are unavailable
before data reads: a successful local `O_NOATIME` open does not establish
their access-time behavior. A missing or blocked `openat2` boundary is also
unavailable, not a reason to follow paths less safely.

Preflight never acquires or try-locks the controller lock. I get `held` only
from a matching device/inode flock in Linux `/proc/locks`,
`observed_unheld` only with complete visibility, or `unknown` for restricted
namespaces, masked kernel evidence, inaccessible information or identity
races. Kernel evidence is read from verified procfs without following links
or crossing child mounts. A lock file's existence is not liveness; a visible
PID is diagnostic, not authorization. I never delete or recreate a lock file
to clear an owner.

On Btrfs, a matching kernel inode can belong to another subvolume. A held
record therefore remains `unknown`/exit 28 rather than `held` when the exact
state root cannot be established. Inaccessible mount information also
makes ownership unavailable.

I inspect a cleanly closed WAL store directly: absent or empty `-wal`
makes the main database authoritative unless a nonempty rollback journal
needs recovery. SQLite reads that image with `mode=ro&immutable=1`, without
locking, sidecars or checkpointing. Database and sidecar signatures,
directory custody and ownership observations must agree before and after.
Held ownership or changed observations mean `retry`/exit 6. A stable
nonempty WAL or journal without a positively identified owner means
`unavailable`/exit 28: normal startup must recover it; preflight cannot
declare it compatible.

A normal standalone or server stop closes its store and removes or empties
its WAL. After a graceful server stop with 0.2.2 or newer, I can use
`preflight --role server` for a definite answer about initialized state.
A refused server start, such as a listener address already in use, also
closes any state it opened without leaving a nonempty WAL.
A server stopped by an older version can leave a nonempty WAL and report
exit 28 even after a successful stop. For that state, I leave registrations
alone and let a normal start recover the log under my supervisor's outer
lock. A subsequent graceful stop with the fixed version closes it cleanly.
I do not delete or truncate the WAL to force an inspection result.

#### Exit status and supervisor action

Normal negative results still print the report, including JSON:

| Exit | Verdict | Meaning |
|---|---|---|
| 0 | `accepted` | The inspected checks predict no startup refusal. |
| 2 | `refused` | The named configuration/path rule refuses, or server startup maps a controller-state fault to its existing `invalid_config` class. |
| 5 | `refused` | The store is newer or has incompatible released-v59 lineage. |
| 6 | `retry` | Ownership is positively held, or evidence changed during this inspection. |
| 13 | `refused` or `failed` | `refused` predicts a startup store failure, including invalid SQLite; `failed` identifies an unexpected I/O/internal failure in preflight itself. |
| 28 | `unavailable` | `preflight_unavailable`: the environment or unrecovered store prevents a decision here. |

Checks stop where startup would refuse; later facts can remain unknown.
Independent failures observed in the same phase use precedence
**13, then 5, 2, 6, 28**. The
[errors guide](../guide/errors.md#preflight-results) lists their named causes.

I prepare registrations only after exit 0, while holding my supervisor's
outer lock. I coordinate with the owner or retry after exit 6; I do not
treat exit 28 as a retry loop. **Exit 0 is unreachable without an environment
change** when procfs visibility is restricted, a required data read uses an unsupported filesystem,
`openat2` is unavailable, or a Btrfs lock identity is ambiguous. In those
environments, or when WAL recovery is required, I leave registrations and
runtime files alone, let normal startup run its own checks under my outer
lock, and read that startup result instead.

#### JSON field reference

`schema_version: 1` identifies this CLI report, not a protocol version.
Null means unobserved or indeterminate, never false:

| Field | Meaning |
|---|---|
| `schema_version`, `verdict` | Report schema and overall `accepted`, `refused`, `retry`, `unavailable` or `failed` decision. |
| `code` | Overall negative code, or null on acceptance. Exit 28 always emits `preflight_unavailable`; `checks[]` and `refusals[]` retain its specific cause. |
| `binary.version`, `binary.store_min`, `binary.store_max` | Binary version and supported migration-stamp range. |
| `state_dir`, `role` | Effective root and selected `standalone` or `server` role. |
| `store.path`, `store.exists`, `store.stamp` | Database path, observed presence and maximum migration stamp. |
| `store.lineage` | `released`, `incompatible`, `not_applicable` or `unknown`. |
| `store.compatibility` | `new`, `compatible`, `upgrade_needed`, `refused` or `unknown`. |
| `store.pending_migrations`, `store.read_basis` | Pending count and `immutable_main` or `unavailable`. |
| `path.safe` | Whether the inspected startup path rules pass; null if not established. |
| `path.would_need_creation` | Missing lock-parent directories startup would create, in parent-first order. |
| `path.would_repair_permissions` | Planned `path`, `current_mode` and `required_mode`, with four-digit octal modes. |
| `ownership.state`, `ownership.pid` | `held`, `observed_unheld` or `unknown`; optional diagnostic PID. |
| `ownership.observations` | Before/after ownership evidence when it changed. |
| `registrations[]` | Current `path`/`exists`, `legacy_path`/`legacy_exists` and `would_copy` for ordinary and custom engine registrations. |
| `access.atime_preserved`, `access.atime_may_have_changed` | Whether all data opens kept no-atime access, and the exact fallback paths otherwise. |
| `checks[]` | Named checks with `name`, `result`, `code` and `detail`. |
| `refusals[]` | Negative causes with `check`, `code`, `detail` and `exit`, deduplicated by cause. |
| `limitations[]` | What this snapshot cannot establish. |

I still serialize preparation and startup with my supervisor's outer lock
and stop old roles before replacing registrations or runtime files. This
check does not predict migration success, disk capacity, credentials or
decryption, `host_name_changed`, engine/hardware readiness, profile acceptance
or admission. An advisory lock cannot constrain a program that ignores it,
and another process can win ownership after this observation. I never hold
`controller.lock` externally while starting a role: startup must acquire
that same existing lock itself.

