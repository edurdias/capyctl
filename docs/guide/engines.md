# Add an engine

Keystone runs the vLLM, SGLang, TensorFold or llama.cpp you already have.
It can prepare an explicitly confirmed engine in your user-owned installation
root, as described below. For manual installation, see
[Install an engine](install-engines.md). An executable outside those built-in
launch or API contracts can run as a [custom engine](#custom-engines).
You register each installation once per machine; Keystone calls it an engine
profile, and a deployment names the profile in `engine`.

## Prepare an engine

Engine preparation is available in **0.3.0**, not a 0.2.x patch. Installation,
registration with approvals, and deployment are three separate confirmations.
Start the standalone role, or select your server context and a host, then preview
an [installation file](#the-installation-file), a closed YAML document usually
named `engine.yaml`:

```bash
keystone engine install --file engine.yaml
keystone engine install --file engine.yaml --host HOST --format json
```

[Walk through an installation](#walk-through-an-installation) shows each step
with its output.

The plan shows the operation ID and digest, destination, origins, commands,
patches, limits and unknown downloads or hashes. Preview runs no engine code,
version check, metadata hook or installer. It does retain verified input data
on the selected host. No system packages, drivers or CUDA toolkits are installed.
Missing prerequisites need your attention outside Keystone.

The executing role takes the Python version, its interpreter and the tool
directories from its flags (`--install-python-version`,
`--install-python-executable`, `--install-tool-directories`), else from
`KEYSTONE_INSTALL_PYTHON_VERSION`, `KEYSTONE_INSTALL_PYTHON_EXECUTABLE` and
`KEYSTONE_INSTALL_TOOL_DIRECTORIES`, else from `engine_install` in its
document. It checks them at each installation request, not at role startup.
Supply both the exact Python version and its absolute executable path, or
neither; the flag and the variable list tool directories with the platform's
path-list separator. Invalid values refuse the request there, rather than
preventing the role from starting with `invalid_config`.
The [configuration reference](../operations/configuration.md#installation-jobs)
lists them.

Standard mode is the lighter default. The description's build code runs as your
host user and can access your files and Keystone's own role credentials, and fetch
from anywhere. A virtual environment is not a sandbox. Package indexes are
address-screened first, but pip's later DNS, redirects and index links are not
pinned to those checked addresses. Strict mode is optional and requires a complete
lock, enforced limits and offline confinement.

The installer always has a wall-clock deadline, at most one hour. The
parallelism settings Keystone passes to a build allow at most two jobs. Memory
is capped only where the role has delegated cgroup-v2 controls; without them
that two-job limit is the only bound, and a build can exhaust host memory. See
[Enforced memory limits](#enforced-memory-limits) for what the role needs and
where enforcement has run.
Source fetches require Git 2.37 or newer; the confirmed job checks the actual Git
before contacting the network. Preview does not run that check.
Some LTS distributions ship older Git; check the actual `git --version`.
Source commands use host tool directories checked to be root- or current-UID-owned
and not group- or other-writable; downloaded tool payloads cannot replace that
Git. These permissions are not integrity protection against same-user standard
builds. Receipts distinguish source Git from a separately locked build Git.

Copy the complete `sha256:…` digest from that preview verbatim, then answer the
terminal confirmation. The bare 64-character lowercase hash is also accepted:

```bash
keystone engine install --file engine.yaml --confirm DIGEST
```

For automation, add `--yes`; it still requires `--confirm DIGEST`. The command
returns after durable admission, not after a potentially long build. Keep the
operation ID and inspect it after a disconnected response; do not submit a new
preview as a retry.
If the description or any accompanying patch or lock file changed, confirmation
returns `confirmation_stale` (exit 2) before checking resources. Preview the
changed files and review the new digest. This also applies after the original
operation ends: use `engine install status OPERATION` to read its result without
confirming the changed files.

Do not inspect status before confirming a preview you intend to use. Status or
cancellation of an operation that never started durably abandons that preview.
If that happens, request and confirm a new one.

```bash
keystone engine install status OPERATION
keystone engine install cancel OPERATION
keystone engine installs
```

Add the same `--host HOST` for a remote job. Every command has text output by
default and accepts `--format json`. A server or host without `engine_install_v1`
refuses installation explicitly; existing engine commands still work.

The build reserves separate memory and disk capacity without evicting models.
If the build will not fit, the refusal names the resource, the bytes requested
and the bytes available to the installer (exit 4). Free the named resource and
confirm the same preview again. Missing observations are not counted as free space.
Cancellation waits for verified worker exit before releasing the build's memory;
uncertain ownership keeps the charge. Retained installation and diagnostic bytes
keep their disk accounting until removal.
After a host-process crash, a zombie build leader does not hold memory once
its group has no live members. Without a delegated cgroup, a kernel that cannot
signal the whole group through a verified process handle may leave descendants
running. The operation stays charged until the host verifies their exit.

Stopping inspection sends no build-cancel request and retains unsettled charges.
Stopping the host or standalone process can interrupt its local build; restart
reconciles the retained charge.

Installation admission refuses while a deployment on that host is initializing.
The reverse is not enforced: a model start is not held back by a running
installer. On a small machine, do not start a model during installation or run
cold builds together on the same memory pool.

After success, status prints the exact `keystone engine add PATH --name NAME`
command. Keystone does not run it. Registration still measures the installed
fingerprint, checks the engine, and requires individually selected option,
external-path, environment and remote-code approvals when a deployment needs
them. The receipt is provenance, not qualification or permission. Manual
`engine add` works as before without receipt provenance.

<!-- SPEC §15.3 / ADR 0044: installation evidence does not establish authenticity. -->

Same-user standard build code can forge both the outside completion record and
the receipt/preview records. The evidence establishes continuity, not authenticity,
and does not make upstream code trustworthy.

Registration reads the complete output once while holding the engines-file lock,
within the total 180-second add budget, with cancellation checks. Other registration
and uninstall changes wait for that lock. A multi-GB environment incurs a full read
proportional to its contents; no real-engine timing has been measured. A timeout
or cancellation is not a reason to rebuild: inspect the engines list first.
Missing or invalid completion evidence exposes `completion_record_unavailable`
and withholds the registration command; do not reconstruct the records.

`engine remove NAME` retires a profile but leaves the installation bytes.
To remove a managed installation, preview its receipt-owned files and confirm
the new uninstall digest:

```bash
keystone engine uninstall INSTALL_ID
keystone engine uninstall INSTALL_ID --confirm DIGEST
```

The preview shows how many entries will be removed, their total apparent bytes,
and up to 16 top-level directory names. `inventory_path` points to the complete
JSON list on the installation host; a trailing slash marks a directory. Its
SHA-256 is `inventory_sha256`. `receipt_sha256` identifies the completed receipt
when one exists. Confirmation checks the inventory again, without rehashing
installed payloads. If the inventory changed, review a new preview.
The walk stays on the installation's filesystem. If removal stops partway
through, run the same preview again, review the remaining entries and confirm
the new digest. Keystone keeps the disk charge until it verifies removal.

Uninstall refuses registered profiles, active or uncertain processes and retained
deployment bindings that use the result. It never removes a manually installed
environment, model weights or shared caches. Install upgrades side by side,
register a new name, and explicitly revise deployments; no approvals are copied.

### The installation file

The file describes one installation: which engine, where it comes from, how it
is built and within which limits. It is closed. An unknown or repeated field is
refused, and so is a version range, a branch name or a shortened commit. It has
no script hooks: Keystone derives every command from the fields and shows them
in the preview. The file is at most 1 MiB.

This one installs the published vLLM 0.35.0 wheel from PyPI in standard mode:

<!-- include: ../examples/engine-install/vllm-0.35.0.yaml -->

A confirmed job installed `vllm==0.35.0` on 2026-12-09 on one x86-64 laptop
with a discrete GPU: 201 packages, 14.3 GB. The file used there is not kept in
the repository. This example names the same package and version, and its
preview is shown [below](#walk-through-an-installation). One installation on
one machine is not qualification of the installer, and CPU and Fake-engine
tests are not qualification either.

Top-level fields:

| Field | Type | Required | Meaning |
|---|---|---|---|
| `schema_version` | integer | yes | `1`. |
| `kind` | string | yes | `engine_install`. |
| `engine` | string | yes | `vllm`, `sglang`, `llamacpp` or `tensorfold`. Confirmation on a terminal asks you to type this name. |
| `platform` | map | yes | `os` (`linux`) and `arch` (`x86_64` or `aarch64`). It must match the machine that runs the job. |
| `python` | map | with `python_wheel` | `version`: the exact three-part interpreter version, such as `3.12.13`. Refused with the other backends. |
| `source` | map | one of three | A Git commit to build. |
| `package` | map | one of three | A package from a declared index. |
| `archive` | map | one of three | A release archive to unpack. |
| `package_indexes` | list | with `python_wheel` | The indexes pip may use. Each has an `id` (letters, digits, `-` and `_`) and a `url`. Refused with the other backends. |
| `install` | map | no | `mode` and `only_binary`. |
| `lock` | map | in strict mode | The lock file. Refused in standard mode. |
| `patches` | list | no | Patches applied to `source`, at most 128. |
| `build` | map | yes | The backend, its limits and its inputs. |
| `prerequisites` | map | no | Host tools the job checks before building. |

State exactly one of `source`, `package` and `archive`. Every URL is HTTPS,
without credentials, a query or a fragment. An origin on `localhost` or
on a private, loopback or link-local address is refused.

`source`:

| Field | Type | Required | Meaning |
|---|---|---|---|
| `git` | URL | yes | The repository. |
| `commit` | string | yes | The full 40-character lowercase commit. A tag, branch or short hash is refused. |
| `subdirectory` | path | no | The directory inside the checkout that holds the project to build. |
| `tree_sha256` | string | no | SHA-256 of Keystone's own listing of the checked-out files, not a Git tree ID. A mismatch fails the job with `source_tree_hash_mismatch`. |
| `submodules` | list | no (default none) | Nested checkouts, at most 128. Each states `path` (relative to the checkout), `git` and a full `commit`. Keystone never reads `.gitmodules`: a submodule you do not list is not fetched. |

`package`, and each entry of `build.packages`:

| Field | Type | Required | Meaning |
|---|---|---|---|
| `name` | string | yes | The package name. |
| `version` | string | yes | One exact version, such as `0.35.0`, `1.2.0rc1` or `2.14.0+cu130`. |
| `index` | string | yes | The `id` of an entry in `package_indexes`. |
| `artifact` | map | no | One exact file instead of an index lookup: `url`, `bytes` and an optional `sha256`. |

`archive` has the same three fields as `artifact`: `url`, `bytes` (required,
above zero) and `sha256` (optional). Without `sha256` the preview shows
`no hash available` for that download. With it, a file that does not match
fails the job.

`install`:

| Field | Type | Default | Meaning |
|---|---|---|---|
| `mode` | `standard` or `strict` | `standard` | See [Standard and strict mode](#standard-and-strict-mode). |
| `only_binary` | boolean | `false` | Passes `--only-binary=:all:` to every pip installation, so a dependency without a wheel fails instead of being built from source. `python_wheel` only. |

`lock` states the `path` of the lock file and its `sha256`. Each entry of
`patches` states `path`, `sha256` and `strip` (0 to 16, the `-p` level). Paths
are relative to the installation file's directory, without `..`, and must
name regular files, not links. A patch is a text unified diff; binary, rename
and symbolic-link patches are refused. Patches need `source`.

`build`:

| Field | Type | Required | Meaning |
|---|---|---|---|
| `backend` | string | yes | `python_wheel` (a virtual environment and pip), `cmake` (a CMake build of `source`) or `native_archive` (unpack `archive`). |
| `limits` | map | yes | The job's resource limits. |
| `env` | map | no | Parallelism settings, from a fixed list. |
| `tools` | list | no | Host tools the build needs, each with `name` (`git`, `cmake`, `ninja`, `gcc`, `clang`, `rust` or `cargo`) and an exact `version`. `cmake` must list `cmake`; `native_archive` takes none. |
| `packages` | list | no | Build packages installed into the environment before the engine. `python_wheel` only. A wheel built from `source` must list `build`. |
| `cmake` | map | with `cmake` | `build_type` (`Release` or `RelWithDebInfo`), `cuda` (default `false`; sets `-DGGML_CUDA`) and `cuda_architectures` (a list of numbers for `-DCMAKE_CUDA_ARCHITECTURES`). |

`build.limits`:

| Field | Required | Format | The role allows at most |
|---|---|---|---|
| `memory` | yes | a whole number and `B`, `KiB`, `MiB`, `GiB` or `TiB` | 12 GiB |
| `swap` | yes | the same; may be zero | 0 |
| `cpus` | yes | a whole number | 2 |
| `timeout` | yes | a whole number and `s`, `m` or `h` | one hour |
| `disk` | yes | as `memory` | 30 GiB |
| `processes` | no (default 256) | a whole number | 256 |

A larger request is lowered to the role's limit. The preview's `limits` shows
the values the job would run with.

`build.env` accepts only `MAX_JOBS`, `CMAKE_BUILD_PARALLEL_LEVEL`,
`CARGO_BUILD_JOBS`, `NINJA_NUM_JOBS`, `OMP_NUM_THREADS`, `NVCC_THREADS` and
`TORCH_CUDA_ARCH_LIST`. The job counts default to two, or to `cpus` when that
is lower, and `NVCC_THREADS` defaults to one. A value in the file can lower
them, not raise them. `TORCH_CUDA_ARCH_LIST` (for example `"12.1"`) applies to
`python_wheel` only. Any other variable is refused.

`prerequisites` states `cuda_toolkit` (an exact version) and `compiler`
(`name`: `gcc` or `clang`, and an exact `version`). When the confirmed job
starts, it runs each declared tool with `--version` (`rustc` for `rust`) and
`nvcc --version` for the toolkit, and stops if the declared version is not in
the output. The preview does not run them.

#### Standard and strict mode

Standard mode resolves dependencies when it installs. The preview lists the
declared downloads and warns that further downloads, their sizes and their
hashes are unknown until the job runs. Build code runs as your user with the
network available.

Strict mode builds offline from a complete lock, and refuses instead of
falling back to standard mode. It needs all of the following:

- `install: {mode: strict}` and a `lock` with the lock file's `path` and
  `sha256`.
- [Enforced memory limits](#enforced-memory-limits) on the role.
- `/usr/bin/bwrap` and unprivileged user namespaces on the host.
- Host tool directories under `/usr`, `/bin`, `/sbin`, `/lib` or `/lib64`.

The lock file is JSON or YAML, and is closed like the installation file:

| Field | Meaning |
|---|---|
| `schema_version` | `1`. |
| `platform` | The same `os` and `arch` as the installation file. |
| `python` | The same `version` as the installation file, when it has one. |
| `roots` | The `id` of each artifact the installation starts from. |
| `artifacts` | 1 to 4096 entries. |

Each artifact states `id`, `role`, `name`, `version`, `url`, `bytes` and
`sha256`, with `dependencies` (a list of other `id` values) where it has any.
The roles are:

| `role` | What it locks | Also required |
|---|---|---|
| `python` | The interpreter archive. `version` is the three-part version. | |
| `runtime_dependency` | The engine package and every package it needs at run time. | `index`: a declared index `id`. |
| `build_dependency` | Each entry of `build.packages` and what it needs. | `index`. |
| `build_tool` | Each entry of `build.tools` and the `prerequisites.compiler`. `name` and `version` match the declaration. | `path` when the executable is not at `bin/<tool>` in the archive. |
| `source` | The source, as a Git bundle. `version` is the full commit. | `origin`: the same URL as `source.git`. |
| `submodule` | One declared submodule, as a Git bundle. | `origin` and `path`, matching the declaration. |
| `archive` | The `archive`, with the same `url` and `bytes`. | |

The lock must cover the interpreter, the source and each submodule, the
package, every build package, every declared tool and the archive, whichever
of them the installation file states. Every artifact must be reachable from
`roots` through `dependencies`; an unreachable or missing one is refused. In
strict mode pip runs with `--no-index --no-deps` against the locked files, and
the interpreter is the locked one, not a host interpreter of the same version.

The release notes record no strict installation of a real engine. The strict
confinement test passed once, as recorded under
[Enforced memory limits](#enforced-memory-limits); that is not qualification.

#### Archives

`native_archive` unpacks `archive` into the installation. A locked interpreter
or tool is an archive too. Keystone accepts a POSIX tar file, plain or
gzip-compressed (`.tar.gz`), that holds only regular files and directories.
Links, special files and unsafe paths are refused. Expansion is limited, and
a gzip file may not expand beyond 64 times its size. `native_archive` takes no
`python`, `package_indexes`, `build.packages`, `build.tools`, `build.env` or
`build.cmake`.

#### A source build

A `cmake` build names a commit and the exact CMake on the host:

<!-- include: ../examples/engine-install/llamacpp-source.yaml -->

Set the `cmake` version to the one `cmake --version` prints on the machine
that runs the job. The job finds CMake and, with `cuda: true`, `nvcc` only in
the role's tool directories: add theirs, such as `/usr/local/cuda/bin`, to
`engine_install.tool_directories`. Source fetches need Git 2.37 or newer.

This build ran once, on 2026-12-10 on one x86-64 laptop with CMake 4.5.1 and
CUDA toolkit 13.5: about 40 minutes under the two-job limit, 1.6 GB. Its
result could not be registered. `engine add` refused the `prefix` directory
that status names, and `prefix/bin/llama-server` failed the version check
because it does not find its libraries in `prefix/lib`. No request was served
from it.

### Enforced memory limits

The preview's `memory_enforcement` says which case applies on the role:
`cgroup_v2` or `bounded_parallelism_only`.

For `cgroup_v2` the role must run where it can create child cgroups with
limits. Keystone looks at the role's own cgroup, and at its parent when the
role sits in a leaf subgroup of a delegated unit. It does not step from a
unit up into a slice. The cgroup it uses must:

- be writable by the role's user;
- list `memory`, `cpu` and `pids` in its `cgroup.subtree_control`;
- have `cgroup.kill` and `memory.swap.max`.

Keystone does not enable controllers itself. A systemd unit with `Delegate=yes`
and `DelegateSubgroup=` is one layout it recognizes. This guide gives no unit
file; check the result with a preview on the role instead:

```bash
keystone engine install --file engine.yaml --format json | jq .memory_enforcement
```

With delegation, each job runs in its own child cgroup with the plan's memory,
swap, CPU and process limits. A build that exceeds its memory limit reports
`oom`, and only that job's worker is stopped.

Without it, a standard-mode job still runs, with the same two-job limit and
these two warnings in its preview:

```text
Bounded parallelism only: no enforced memory ceiling; the build may exhaust host memory.
Without cgroups, standard-mode processes can escape process-group tracking (for example via setsid); surviving escaped processes cannot be proven absent or safely reclaimed by the worker.
```

Strict mode refuses without it.

Where this has run: on 2026-12-09, on one x86-64 laptop with a discrete GPU.
The three Linux enforcement tests passed there inside a delegated user
cgroup-v2 scope (`delegated_scope_has_enforced_limits_when_available`,
`cgroup_oom_stops_only_the_install_worker` and
`strict_scope_denies_network_and_outside_writes`), and the vLLM 0.35.0
installation above was previewed with `memory_enforcement: cgroup_v2` before
it was confirmed. The tests need those kernel controls, so an ordinary test
run skips them. One machine on one date is not general qualification, and CPU
and Fake-engine tests are not qualification.

### Walk through an installation

The output below comes from the 0.3.0 release binary and a CPU-only standalone
role. Nothing was confirmed on it, so the transcripts stop at the preview. The
steps after confirmation are described in words; the numbers quoted for them
are from the 2026-12-09 installation of `vllm==0.35.0` on one x86-64 laptop
with a discrete GPU. `jq` picks fields out of the JSON output. Without
`--format json` each field prints as one row.

**1. Give the role an interpreter.** A `python_wheel` installation needs the
exact interpreter that `python.version` names. The role does not search for
one. Start it with both facts, naming your own interpreter. The environment
is one way; `--install-python-version` and `--install-python-executable` on
`keystone start standalone`, or `engine_install.python` in the role document,
are the others:

```bash
export KEYSTONE_INSTALL_PYTHON_VERSION=3.12.13
export KEYSTONE_INSTALL_PYTHON_EXECUTABLE=$HOME/.local/share/uv/python/cpython-3.12.13-linux-x86_64-gnu/bin/python3.12
keystone start standalone
```

A role started without them refuses the preview of a `python_wheel` file,
exit 2:

```text
error [invalid_engine_install]: invalid_engine_install: installation document: exact Python interpreter is not available in supplied host facts
```

The `cmake` and `native_archive` backends need no interpreter.

**2. Check the file on this machine.** `--preview` reads the file and prints
the plan without contacting a role. It takes the interpreter from
`--python-version` and `--python-executable`, else from the same two
variables in your shell. It keeps nothing, so its digest cannot be confirmed,
and it always reports `bounded_parallelism_only` because it does not look at
the role's cgroup. With `--host HOST` it is the ordinary preview on that host.
For the vLLM file [above](#the-installation-file), saved as `engine.yaml`:

```bash
keystone engine install --file engine.yaml --preview --format json \
  | jq '{operation, digest, mode, destination, memory_enforcement, network_during_build, limits, downloads}'
```

```json
{
  "operation": "01M9EAZG3MP53BXNSCSYCXS2KR",
  "digest": "852c6de43935cdcfa5dd5b3de0e2df230a411b8ad11a991bc94802d780b0503b",
  "mode": "standard",
  "destination": "/home/me/.local/share/keystone/engine-installs/01M9EAZG3MP53BXNSCSYCXS2KR",
  "memory_enforcement": "bounded_parallelism_only",
  "network_during_build": true,
  "limits": {
    "cpus": 2,
    "disk": 32212254720,
    "memory": 12884901888,
    "processes": 256,
    "swap": 0,
    "timeout": 3600
  },
  "downloads": [
    {
      "bytes": null,
      "destination": "/home/me/.local/share/keystone/engine-installs/01M9EAZG3MP53BXNSCSYCXS2KR/downloads/vllm",
      "expected_sha256": null,
      "hash_status": "no hash available",
      "identity": "vllm==0.35.0 (index pypi)",
      "origin": "https://pypi.org/simple"
    }
  ]
}
```

The plan also lists the commands the job would run and its warnings:

```bash
keystone engine install --file engine.yaml --preview --format json | jq -r '.invocations[].argv | join(" ")'
```

```text
/home/me/.local/share/uv/python/cpython-3.12.13-linux-x86_64-gnu/bin/python3.12 -B -m venv /home/me/.local/share/keystone/engine-installs/01M9EAZG3MP53BXNSCSYCXS2KR/venv
/home/me/.local/share/keystone/engine-installs/01M9EAZG3MP53BXNSCSYCXS2KR/venv/bin/python -m pip --isolated install --index-url https://pypi.org/simple vllm==0.35.0 --disable-pip-version-check --report /home/me/.local/share/keystone/engine-installs/01M9EAZG3MP53BXNSCSYCXS2KR/reports/1.json
```

```bash
keystone engine install --file engine.yaml --preview --format json | jq -r '.warnings[]'
```

```text
Pins and hashes do not establish trust, reproducibility, qualification or readiness. Install, register-and-approve and deploy require separate confirmations.
Bounded parallelism only: no enforced memory ceiling; the build may exhaust host memory.
Without cgroups, standard-mode processes can escape process-group tracking (for example via setsid); surviving escaped processes cannot be proven absent or safely reclaimed by the worker.
Standard mode runs upstream build code as the user with filesystem and network access; transitive/build-time downloads, sizes and hashes may be unknown until installation. Index-provided hashes must be checked; otherwise record an observed hash.
Standard mode upstream code can fetch from elsewhere and read the host user's files and Keystone role credentials.
Package indexes receive only prechecks; subsequent pip DNS, redirect and index-link traffic is not address-pinned.
```

**3. Preview on the role.** Without `--preview`, the CLI sends the file, its
patches and its lock to the role. The role keeps them and answers with a plan
bound to an operation: an `operation_id`, and a `digest` that starts with
`sha256:`. This is the [source file](#a-source-build), which needs no
interpreter, saved as `engine.yaml` in another directory and previewed on the
same role:

```bash
keystone engine install --file engine.yaml --format json \
  | jq '{operation_id, digest, mode, destination, memory_enforcement, downloads}'
```

```json
{
  "operation_id": "01M9EAZN2GN7TBTKC0XTX1RSJF",
  "digest": "sha256:19807808fb0d2d543ae8c96eca62f8aae88eaa0dfb16fe41408491db9cf22884",
  "mode": "standard",
  "destination": "/home/me/.local/share/keystone/engine-installs/01M9EAZN2GN7TBTKC0XTX1RSJF",
  "memory_enforcement": "bounded_parallelism_only",
  "downloads": [
    {
      "bytes": null,
      "destination": "/home/me/.local/share/keystone/engine-installs/01M9EAZN2GN7TBTKC0XTX1RSJF/downloads/source.bundle",
      "expected_sha256": null,
      "hash_status": "no hash available",
      "identity": "171527522610996f5f0acf12334e185156ca8f44",
      "origin": "https://github.com/ggml-org/llama.cpp.git"
    }
  ]
}
```

Read the whole plan before you go on: the destination, each download, each
command and each warning. Keep the operation ID.

**4. Confirm by digest.** Pass the digest from the role's preview, with the
same unchanged file:

```bash
keystone engine install --file engine.yaml --confirm sha256:19807808fb0d2d543ae8c96eca62f8aae88eaa0dfb16fe41408491db9cf22884
```

On a terminal, Keystone repeats the standard-mode warning and asks you to type
the engine name from the file (`llamacpp` here, `vllm` for the first file).
Any other answer is `declined` and nothing starts. `--yes` skips the question
and still needs `--confirm`. Without a terminal and without `--yes` the
command stops with `not_interactive`. The command returns once the role has
accepted the job, not when the build ends.

**5. Follow the job.** Ask for the same operation as often as you like:

```bash
keystone engine install status 01M9EAZN2GN7TBTKC0XTX1RSJF
```

`state` goes from `planned` through `downloading` and `building` to
`installed`, or ends as `failed`, `cancelled` or `outcome_unknown`. `charged`
says whether the job still holds a charge against the host's capacity, and
`disk_bytes` what it occupies on disk. Once the job is `installed`, status adds a summary of its receipt,
with `installed_package_count` and `manifest_entry_count`, and the
registration command. The 2026-12-09 installation recorded 201 packages and
98,756 manifest entries in 14.3 GB.

**6. Cancel.** This cancels the operation previewed in step 3, which was never
confirmed:

```bash
keystone engine install cancel 01M9EAZN2GN7TBTKC0XTX1RSJF --format json \
  | jq '{operation_id, state, error, charged, disk_bytes, uninstall_pending}'
```

```json
{
  "operation_id": "01M9EAZN2GN7TBTKC0XTX1RSJF",
  "state": "cancelled",
  "error": "never_started",
  "charged": false,
  "disk_bytes": 0,
  "uninstall_pending": false
}
```

`never_started` means the preview was abandoned before a job existed. Its
digest can no longer be confirmed; preview again to install. Status on that
operation now prints the same record. Cancelling a running job asks its worker
to stop. The job's memory stays charged until the role has verified that the
worker exited. The release notes list cancellation of a running job as not yet
checked live.

**7. List installations.**

```bash
keystone engine installs --format json | jq '{installations, next_operation_id}'
```

```json
{
  "installations": [],
  "next_operation_id": null
}
```

The list is empty here because the role never started a job: a preview that
was not confirmed, or was cancelled first, is not listed. Each confirmed job
has a record there with the fields its status shows.

**8. Register the engine.** Status of an `installed` job prints the command,
in the form `keystone engine add PATH --name NAME`. The path is the `venv`
directory inside the destination for `python_wheel`, and `prefix` for the
other backends. The suggested name is `engine-` and the operation ID in lower
case. It is a suggestion; the 2026-12-09 check registered its installation as
`vllm-installed`. Run the command yourself, on the installation host and as
the role's user. It measures and checks the engine like any other
[`engine add`](#add-one), then the profile can be named in a deployment. That
check went on to serve a chat completion from the installed engine.

**9. Uninstall.** The installation ID is the operation ID. Remove the profile
first, then preview the removal and confirm the digest it prints:

```bash
keystone engine remove NAME
keystone engine uninstall INSTALL_ID
keystone engine uninstall INSTALL_ID --confirm DIGEST
```

The preview states `entry_count`, `total_bytes`, `top_level_directories`,
`inventory_path`, `inventory_sha256`, `receipt_sha256` and the `digest` to
confirm. On a terminal the confirmation asks you to type the installation ID.
On 2026-12-09 the preview listed 112,880 entries in 14.0 GB; after
confirmation the record showed `disk_bytes: 0` and the directory was gone.

There is nothing to uninstall for a preview that was cancelled before it
started. For the operation cancelled in step 6, exit 2:

```text
error [operation_not_found]: operation_not_found: The preview was cancelled before installation; there is nothing to remove.
```

**10. Resume an interrupted uninstall.** If removal stops after confirmation,
the installation reports `uninstall_interrupted` and keeps its disk charge.
Fix the reported cause, then run the same two commands again on the same
host, with the same installation ID. The preview lists what is left; confirm
its new digest, not the earlier one.

```bash
keystone engine uninstall INSTALL_ID
keystone engine uninstall INSTALL_ID --confirm NEW_DIGEST
```

The release notes record no live check of an interrupted removal.

### Troubleshoot a failed installation

Read the failed operation rather than confirming it again:

```bash
keystone engine install status OPERATION
keystone engine install status OPERATION --format json
```

Status includes the last command's phase, program name and exit code or signal
when recorded. It never includes that command's arguments or environment.
The `log_path` names the job's `build.log` on the executing host; for a remote
job, add the same `--host HOST` and do not look for that path on the client.
Status also returns `log_tail`, at most 64 KiB, redacted with the engine-log
export's credential rules. Text output preserves line breaks but shows terminal
controls as visible escapes. Tails may be shortened further so diagnostic
storage cannot delay the terminal outcome or release of its charge. Lines cut
by retained-log truncation are omitted; linked log files are not served.
`log_tail_truncated` means earlier output was omitted. Older jobs may lack
command metadata; `log_status: missing` or `unreadable` means no tail could be
read, not that the failed operation should be retried.

Fix the reported tool, build input or limit, then review and confirm a new
retained preview. Keep uncertain operations for reconciliation; do not delete
their journals or clear their charges by hand.

## Find your installations

```bash
keystone engine detect
```

```text
ENGINE   VERSION   CUSTOM   ENVIRONMENT                SOURCE
sglang   0.5.21    no       /home/me/venvs/sglang      venv
vllm     0.31.0    no       /home/me/venvs/vllm        venv
```

`detect` only reads package metadata; it runs nothing. It looks on your
`PATH`, in conda, uv and pipx environments, `~/venvs/*`, `~/.venv`,
`~/.virtualenvs`, `/opt/*` and any virtual environment directly in your home
directory. Add `--path <dir>` to search somewhere else.

## Add one

Name the environment directory, its `bin/vllm` or its `bin/python3`:

```bash
keystone engine add ~/venvs/vllm
```

```text
Registered vllm (vllm 0.31.0)

  Executable     /home/me/venvs/vllm/bin/vllm
  Deep park      enabled
  CUDA           /usr/local/cuda
  Engines file   /home/me/.config/keystone/engines.yaml (revision 1)
  Published      when keystone starts
saved to /home/me/.config/keystone/engines.yaml (revision 1); start keystone (`keystone start standalone`) to use it
no keystone answered on /home/me/.local/state/keystone/control.sock; if it is already running with another --state-dir or --config, restart it to publish this profile, and pass the same option to `keystone engine`
```

The profile is named after the engine: `vllm` or `sglang`. Keystone runs the
engine once to check its version and whether it supports parking, and records
the CUDA toolkit it finds for the engine's kernel builds.

SGLang must be installed as a regular package in the environment's
`site-packages`. Keystone starts it with the `.pth` files there left unrun, so
an editable install (`pip install -e`, as in the official `lmsysorg/sglang`
image) cannot load, and `engine add` refuses it before running anything:
`installation_unsupported:editable`, exit 17. Standalone refuses each launch of
such an installation with the same code, including one named
with `--sglang-bin` or `local_engine`. An enrolled host refuses it too toward
a 0.2.0 server. Toward an older server the engine starts and fails at once with
`engine_import_failed`, without ending the control session. Reinstall SGLang without
`-e` ([Install an engine](install-engines.md#sglang-100-or-0523)).

That output is from a first run, before Keystone was started: the engine is saved
and used from the first start. If Keystone is running, it uses the engine at once
and prints `Published      yes`, as below.

On a GPU machine that runs a host, the same command adds the engine to the
host: the host records the file it was started with, and the engine commands
use it.

The engines file lives beside the role's config file, not under `--state-dir`
(which only picks the role's state and control socket). For a separate test
setup, set both `--config` (or `XDG_CONFIG_HOME`) and `--state-dir`, and give
the CLI and the running role the same ones.

## Custom builds

The [SGLang 1.0.0 / 0.5.23 recipe](install-engines.md#sglang-100-or-0523) uses a noneditable
wheel. Its launch policy has CPU coverage, but it remains `CUSTOM yes`;
these fixes do not add it to the verified version list.

`CUSTOM yes` means a version other than vLLM 0.29.0 to 0.32.0 and 0.35.0, SGLang 0.5.20 to 0.5.22 and 1.0.0 or
TensorFold 0.6.0 to 0.6.3, 0.6.5 and 0.6.6, the versions this release of Keystone knows; every
llama.cpp build shows `yes` for now ([llama.cpp](#llamacpp)). Keystone still runs it. A custom build is
not a [custom engine](#custom-engines): Keystone still knows its options. Give it its own
name so it does not replace your main one.

vLLM 0.33.0 and 0.34.0 have source-audited launch interfaces, but still
show `CUSTOM yes` pending live qualification. vLLM 0.35.0 shows `CUSTOM no`
after one live chat and deep-park row on a discrete GPU. The
`draft_lm_head_quantization` speculative-config key is admitted with named
approval; upstream 0.33.0 to 0.35.0 accept it, while 0.32.0 does not.
SGLang 0.5.22's recorded chat, deep-parking and decision runs justify its
verified entry; this does not certify new embeddings combinations.
CPU and Fake-engine tests are not qualification.

```bash
keystone engine add ~/venvs/vllm-nightly --name vllm-nightly
```

```text
Registered vllm-nightly (vllm 0.33.0rc1)

  Executable     /home/me/venvs/vllm-nightly/bin/vllm
  Deep park      enabled
  CUDA           /usr/local/cuda
  Engines file   /home/me/.config/keystone/engines.yaml (revision 2)
  Published      yes
```

A deployment then uses it with `engine: vllm-nightly`. Other options:
`--arg` adds an engine argument to every launch (repeatable),
`--deep-park disabled` turns parking off for this engine, and
`--drift refuse` refuses a launch if the installation's files changed since
you added it.

Some engine options read a path or run code, so a deployment may pass them in
`extra_args` only if the engine allows them. `--approve-option` allows one by
name and `--approve-path` names a directory its path may be inside (both
repeatable; the directory must be absolute). For a vLLM build that serves a
local draft model:

```bash
keystone engine add ~/venvs/vllm-nightly --name vllm-nightly \
  --approve-option=--speculative-config --approve-path /srv/drafters
```

SGLang's draft model is `--approve-option=--speculative-draft-model-path`.
They are written to `engines.yaml` as `security.approved_options` and
`security.approved_paths`, which you can also edit there.

Some checkpoints ship their own Python (a model class or a configuration the
engine does not have yet), and the engine runs it only with
`trust_remote_code`. A deployment asks for it with
`engine_config.trust_remote_code: true`, and Keystone refuses that unless the
engine allows it. `--allow-remote-code` allows it:

```bash
keystone engine add ~/venvs/vllm --name vllm-remote-code --allow-remote-code
```

It is written to `engines.yaml` as `security.trust_remote_code: true`, and
`keystone engine add` shows `Remote code   allowed`. The code runs as the
engine's user with everything that user can reach, so allow it only for
checkpoints you trust, and keep it on its own engine name so your other
deployments do not get it. vLLM and SGLang take it; TensorFold and llama.cpp run
no code from a checkpoint, so `engine add` refuses it for them. For the role's
own engine (`--vllm-bin` and the others), the setting is `--trust-remote-code
true` on `keystone start` ([Configuration](../operations/configuration.md)).

Keystone counts a draft model when it sizes a deployment: its weights in the
memory request, its CUDA graphs in the memory reserved for the first start,
and its KV cache layers in the context it fits to the KV cache.

On SGLang, `memory.kv_cache` is the size of the KV cache, as on vLLM. A hybrid
model (one with linear-attention layers) also keeps a state for each running
request, beside the KV cache, so its `memory.request` has to hold the weights,
the KV cache and that state. With a `memory.request` you state, Keystone runs
your `max_concurrent_requests` (or as many as fit, up to 8) and refuses to start
when they do not fit, naming the memory request they need: Qwen3.8-27B with
DFlash2, a 16 GiB KV cache and 8 requests needs about 65 GiB. Without one,
Keystone adds that state to the memory request it derives, for your
`max_concurrent_requests` (or 8), as far as the GPU or the memory pool holds
it, and `keystone status deployment` says "Running limited to N requests by the
state cache" when it holds fewer than Keystone accepts (32 per deployment, or
your `max_concurrent_requests`). Requests past the running limit wait in
SGLang's queue. The default is 8, as on TensorFold, because the state grows with
each running request: Qwen3.8-27B with DFlash2 holds about 16 GiB of state for 8
requests and about 61 GiB for 32. Set `max_concurrent_requests` to run more.

## TensorFold

TensorFold comes in two lines, both the engine `tensorfold` in a deployment:
the Python line, 0.6.x, installed in a venv (this section), and the native
line, 1.x, a single binary from a release archive
([TensorFold native](#tensorfold-native-1x) below). Which one a deployment
runs is a property of the engine profile it names.

Keystone runs TensorFold 0.6.0 to 0.6.3, 0.6.5 and 0.6.6 from a plain venv. TensorFold builds
CUDA kernels the first time it starts, so the machine needs `nvcc`, `ninja` and
a C++ compiler where the engine can find them: the venv's `bin`, the CUDA
toolkit's `bin`, or `/usr/local/bin`, `/usr/bin`, `/bin`. Either install a system
CUDA toolkit, or (0.6.1 and later) put the compiler in the venv with pip:

```bash
pip install ninja "cuda-toolkit[nvcc,cccl]==13.0.*"
```

Keystone finds that `nvcc` under the venv's `site-packages/nvidia`. A C++ compiler
still comes from the system. `engine add` checks all of this and names what is
missing; it never uses your shell's `PATH`.

```bash
keystone engine add ~/venvs/tensorfold
```

```text
Registered tensorfold (tensorfold 0.6.6)

  Executable     /home/me/venvs/tensorfold/bin/tensorfold
  Deep park      disabled
  CUDA           /usr/local/cuda
  Engines file   /home/me/.config/keystone/engines.yaml (revision 1)
  Published      when keystone starts
saved to /home/me/.config/keystone/engines.yaml (revision 1); start keystone (`keystone start standalone`) to use it
no keystone answered on /home/me/.local/state/keystone/control.sock; if it is already running with another --state-dir or --config, restart it to publish this profile, and pass the same option to `keystone engine`
```

TensorFold has no way to free its memory while it runs, so a TensorFold model
does not park: when Keystone needs the memory, or the model sits idle past
`ready_idle_timeout` (off unless set), Keystone waits for its requests to finish, stops it, and starts it again on the next
request. `keystone park deployment` refuses a TensorFold model; use `stop` or let
Keystone switch it. A TensorFold deployment states its memory with `resources`
and its `context_length`:

```yaml
schema_version: 1
kind: deployment
name: nemotron
engine: tensorfold
model: nemotron-3.5-lightning-30b-a3b-4bit
residency: restart_only
devices: [{id: gpu0}]
resources: {gpu: 30GiB, ram: 2GiB}
engine_config:
  context_length: 32768
```

`gpu` is what TensorFold holds on the GPU and `ram` what its process holds in
host RAM. Keystone reserves both while the model starts, runs and stops, and
nothing once it is stopped: a TensorFold model never parks. On a discrete card
`gpu` is reserved on the card and `ram` in host RAM; on a GB10 both come from
the one memory pool, so Keystone reserves their sum, 32 GiB. The values above fit
Nemotron 3.5 Lightning 30B-A3B 4-bit with a 32768-token context on a GB10:
TensorFold estimated 27.7 GiB at startup and Keystone measured a 20.2 GiB peak.

`keystone validate config` lists what the two figures stand for; with
`--host <host.yaml>` it names the memory domains they are reserved in:

```bash
keystone validate config --file docs/examples/deployment-tensorfold.yaml
```

```text
docs/examples/deployment-tensorfold.yaml is a valid deployment document

Resources
  cold     gpu 30GiB, ram 2GiB
  ready    gpu 30GiB, ram 2GiB
  parking  gpu 30GiB, ram 2GiB
  parked   gpu 0B, ram 0B
  wake     gpu 30GiB, ram 2GiB

Not checked
  resolution against a host: pass --host <host.yaml> to check the runtime profile, placement, the host's devices and capacity, and timeouts, and to see the host's defaults; a TensorFold profile under another name than tensorfold is recognised only there
  whether each allowed host is enrolled, online and has published (host_unpublished)
  which runtime profiles the host's role accepted and published after measuring each installation (profile_not_published)
  the host's current resource policy as the server stores it (resource_policy_unavailable)
  route and deployment-name conflicts with existing deployments (route_conflict)
  a new checkpoint's digest, measured on the host after acceptance (checkpoint_digest_pending)
```

The long form spells those five phases out, each with its `allocations` (a
memory domain of the host, its `bytes` and `host_kv_bytes`) and `devices`. It
is still accepted, and needed when a phase differs, for example a start that
needs more than the running model. The short form is for a model that does not
park: it means `residency: restart_only`, and any engine takes it.

The GPU figure is also TensorFold's memory cap: Keystone starts it with
`TENSORFOLD_CUDA_MEMORY_LIMIT_GB` set to it (on a GB10, to the sum; in the long
form, to the `ready` bytes). Without a cap TensorFold sizes
itself from the machine's free memory: with `--parallel` its caches grow as
requests get longer, and it keeps long prompts' states for later turns, past what
Keystone reserved. TensorFold 0.6.3 and later honour the cap;
earlier versions ignore it. The cap covers what TensorFold allocates on the GPU,
not the rest of the process, so leave a few GiB above what the model needs. A
window that does not fit beside the streams is refused by TensorFold at start,
or its requests wait, instead of taking memory Keystone did not reserve.

TensorFold decodes several requests together only when it is told how many.
Keystone starts it with `--parallel` set to the deployment's
`max_concurrent_requests`, or 8 when the deployment does not set it; requests
past that wait in TensorFold's queue. Lower than vLLM's 32 because TensorFold
reserves its drafter's buffers for every stream at start, inside the GPU
figure: Qwen3.8-27B with DFlash2 and a 32768-token context needs about 28 GiB
for one stream and 0.7 GiB more for each other one. A context that no longer
fits is refused at start, and `keystone status deployment` says to lower
`max_concurrent_requests` or `context_length`, or raise `gpu`. The streams'
KV caches grow as their requests get longer: a new request waits while it would
not fit beside the others. To serve one request at a time, set
`max_concurrent_requests: 1`.
`--parallel` in `extra_args` also works and wins over the default; beside
`max_concurrent_requests` it is refused. Status shows the count:

```text
Streams up to 8 requests decoded together (Keystone default)
```

TensorFold 0.6.3 to 0.6.5 run Nemotron-H models one request at a time whatever
`--parallel` says, and status shows one stream for them.

A drafter works as a draft model does for vLLM and SGLang: allow it when you
add the engine, with the directory that holds your drafters,

```bash
keystone engine add ~/venvs/tensorfold --name tensorfold-drafter \
  --approve-option=--drafter --approve-path /srv/drafters
```

then pass it in the deployment with
`accept_extra_args: true` and `extra_args: [--drafter, /srv/drafters/my-drafter]`.
Keystone does not download drafters; without one it starts TensorFold with
`--drafter none`, so TensorFold never picks one from a cache. That turns off an
external draft model only: a checkpoint with built-in MTP heads, such as
Nemotron, still drafts (the response's `tensorfold` record shows
`"drafts":true`).

Some models need an explicit choice. TensorFold 0.6.1 and later refuse to start Qwen3.8
dense (Qwen3.8-27B) on an NVIDIA GPU without a drafter, and the start fails
with `TensorFold needs a drafter for this model: name one with --drafter, or
add --no-drafts to turn drafts off`. To run it without drafts, turn them off;
`--no-drafts` needs no approval when you add the engine:

```yaml
engine_config:
  context_length: 32768
  accept_extra_args: true
  extra_args: [--no-drafts]
```

Keystone then passes `--no-drafts` in place of `--drafter none`. `--no-drafts`
also turns off built-in MTP drafts; `--mtp-drafts 0` does the same and is
ordinary too. A deployment that passes both `--no-drafts` and `--drafter` is
refused. The first start builds kernels and can take several
minutes; Keystone allows it up to 30 minutes, and later starts reuse the build.

TensorFold is checked on NVIDIA GB10 (unified memory) in this release. On a
discrete GPU it runs, but no live check has passed there yet.

### TensorFold native (1.x)

TensorFold 1.0 and later is a native binary, `bin/tensorfold-native`, shipped
as a release archive; `pip install` stops at 1.0 and the Python engine stays
on 0.6. Unpack the archive and keep its complete release root together,
including `bin`, `lib` and any `share` tree; that root is the installation:

```bash
keystone engine add ~/tensorfold-1.0.0
```

`engine add` takes the release directory, its `bin` or the binary itself.
It runs `tensorfold-native --version` and checks the answer against the
`VERSION` file, checks every file `SHA256SUMS` lists (a release changed after
it was unpacked is refused `engine_unsupported`; a release without the file
registers, and `engine list` says the publisher's list was absent), and reads
`tensorfold-native capabilities --json` for the flags Keystone renders, the
memory cap variable and the model families the build reads. No compiler or
CUDA toolkit is needed: nothing is built at run time, and the first start
is an ordinary one. The fingerprint covers every file of the release,
including shared libraries and any CUDA kernel tree, so replacing one is
drift. The profile is written with `line: native`.

The profile is named `tensorfold` when no profile has that name. With a
0.6 profile already named `tensorfold`, `engine add` writes nothing and asks
for `--name`; the two profiles live side by side, and a deployment picks one
with `engine:`:

```bash
keystone engine add ~/tensorfold-1.1.5 --name tensorfold-1-1-5
```

Native 1.3.7 is the current 0.2.0 compatibility target, not certified;
1.2.6 remains compatible and uncertified. Follow the
[1.3.7 archive recipe](install-engines.md#tensorfold-native-137-qualification-pending)
for aarch64 or x86_64 and register the complete root, including the
fingerprinted grammar library and any packaged CUDA captures.
The [source audit](../design/adr/0039-tensorfold-1.md#amendment-a2-2026-12-01-native-137-compatibility-not-certification)
records the exact TF1–TF14 live evidence still owed; it changes no certification table.
CPU and Fake-engine tests are not qualification.

`keystone engine detect` lists `tensorfold-native` binaries on `PATH`, in
`~/*/bin`, `/opt/*/bin`, `/usr/local/bin` and every `--path`, with the
version their `VERSION` file names; it runs nothing. The role's own engine
(`--tensorfold-bin`, `local_engine.tensorfold`, `KEYSTONE_TENSORFOLD_BIN`)
takes a `tensorfold-native` path as well.

**Certified and uncertified.** Keystone certifies TensorFold native 1.0.0 and
1.1.5 with Nemotron 3.5 Lightning 30B-A3B 4-bit
(`TensorFold/NVIDIA-Nemotron-3.5-Lightning-30B-A3B-MLX-4bit` at revision
`d9d758fb83953437f7263256b0d96157e2a348b8`, or its earlier repository id at
the same revision) on a GB10, each version once its live rows pass; until
then both run as uncertified setups and say which rows certify them. Any
other native version registers and runs as an uncertified custom setup: it is
never refused for its version, and `engine list`, `keystone status
deployment` and `keystone validate config` say it is not certified. Any other
checkpoint runs uncertified too, with the note "not certified: TensorFold
native certifies only Nemotron 3.5 Lightning at revision d9d758f on a GB10".
When the checkpoint's `config.json` names a family or weight format the
installation's capabilities document does not list, the note adds that the
engine is expected to refuse it at start; if it does, the start fails with
that note and points to the 0.6 line. Until the native rows pass, 0.6.6 stays
the documented way to run Nemotron 3.5 Lightning on a GB10; once they pass,
the native line is, and 0.6.6 stays the way for every other TensorFold model.

**Deployments.** A native deployment states `resources` and
`context_length` as a 0.6 one does, and `max_concurrent_requests` renders
`--parallel` (8 when not set; `--parallel` in `extra_args` instead works, not
both). The early 1.x full-window memory figures are not a measurement for
1.3.7: newer families can use page pools and grow prompt caches inside
their engine budget. Size `resources` for weights, admitted streams,
prompt cache, scratch buffers, CUDA graphs and context. For the original
Nemotron 3.5 Lightning 4-bit setup, weights are 17.25 GiB and each full
32768-token stream was computed at about 0.29 GiB; its `{gpu: 30GiB,
ram: 2GiB}` example remains the 0.6.6 figure until the live rows measure
1.3.7. A start that does not fit is refused by the engine; lower concurrency
or context, or raise the declaration, never remove the cap. Keystone starts it with
`TENSORFOLD_CUDA_MEMORY_LIMIT_GB` set to the declared allocation and
`TENSORFOLD_MEMORY_RESERVE_GIB=2`, so the engine's own reserve does not
refuse a start Keystone's memory accounting admitted.

Refused on the native line: typed `kv_cache_dtype` (Keystone has no native
mapping, even though newer engines expose `--kv-cache`), `model.draft`
and `--drafter` (Keystone uses the checkpoint's own MTP head;
`--no-drafts` turns that off), a `topology` (one GPU, no group), `api:
decisions`, and `residency: deep` or `host_backed`. Its option checks compare
exact names, as the binary does ([Engine options](engine-flags.md#tensorfold-native-100-and-115));
1.1.5's `--idle-unload` is reserved, since the idle policy is Keystone's.
`--compact-at`, `--compact-keep` and `--compact-memory` are ordinary options,
refused under `retention: zero`, as are 1.1.5's `--record`, `--learn*` and
`--recall*`, which write request state to disk
([Data retention](../operations/data-retention.md#zero-data-retention)).
Native `--unix-socket` and 1.3.7's `--listen-fd` are reserved because
Keystone owns the listener. `--config`, CORS/proxy/route-policy overrides,
`--pp` and `--confidential` are reserved too: confidential mode refuses the
memory-cap environment Keystone must set, so it cannot replace zero retention.
`--prompt-cache-disk`, `--spill-gib`, folded-memory `--slide`/`--slide-graph`,
`--fsr-route-trace` and `--manage-voices` remain ordinary only under standard
retention. Request journals, reply logs, content traces, external model or
library overrides and rank aliases cannot be restored by environment approval.
Ordinary new controls include `--log-json`, connection limits,
`--execution-witness`, `--tool-think-close`, `--cache-salt-per-key`,
`--request-voices` and `--vision-image-share`.

**Running.** The engine opens its port only once the model is loaded, so
Keystone waits through refused connections, then needs `/health` to answer
`status: ok` with the served name and `max_batch_size` equal to the
rendered `--parallel` (`effective_args_mismatch` otherwise), the name in
`/v1/models` and an answer to the chat probe. It is idle when `/metrics`
reads `tensorfold:requests_running` and `tensorfold:requests_waiting` both 0;
a stop waits for that, as on 0.6. After the probe, and whenever Keystone
checks the engine again, any listener of the engine's process off
`127.0.0.1` and `::1` stops it (`tensorfold_listener_exposed`). It never
parks: `keystone park deployment` is refused, and a stop and the next start
are the restart. LMCache is off, as on 0.6.

## llama.cpp

Keystone runs llama.cpp's `llama-server` from v0.6.0 through the newest audited
release, v1.1.0, one GGUF model per deployment. llama.cpp is a single binary,
not a Python environment: build it
([Install an engine](install-engines.md#llamacpp-v110)) and name the binary,
the directory that holds it, or the install prefix above its `bin`:

```bash
keystone engine add ~/llama.cpp/build/bin/llama-server
```

```text
Registered llamacpp (llamacpp 0.6.0)

  Executable     /home/me/llama.cpp/build/bin/llama-server
  Deep park      disabled
  Engines file   /home/me/.config/keystone/engines.yaml (revision 1)
  Published      when keystone starts
```

`engine add` runs `llama-server --version` once and reads the version and the
commit it prints (`version: 0.6.0 (build 1, commit d81235049)`). The profile's
version reads `0.6.0+d81235049`: the build number depends on the clone, so the
commit names the build. Keystone fingerprints the binary together with the
`lib*.so` files beside it (or in `<prefix>/lib`), since `llama-server` loads
its code from them; a rebuild in place is a change of installation. A symbolic
link is refused, naming its target: register the target. `engine detect`
finds `llama-server` on your `PATH`, in `~/llama.cpp/build*/bin`,
`/opt/*/bin` and `/usr/local/bin` without running it.

`engine add` refuses a machine that has `/etc/llama.cpp/config.ini`
(`engine_unsupported`), and a launch is refused while that file exists
(`engine_config_file`): llama-server reads it as options Keystone cannot see.
Your own `~/.config/llama.cpp/config.ini` is not read, because Keystone points
the engine's configuration directory at an empty one of its own.

Every llama.cpp build lists as `CUSTOM yes` for now. A build of v0.6.0 runs;
`custom` only says this release has not finished checking llama.cpp.
The newest audited release is v1.1.0 (`17152752`), following v1.0.0
(`b1b770d9`), v0.9.0 (`cd959ba`) and v0.7.0 (`620d222`). Their tag builds,
including `-dev` builds at the tag commit, are recognized; a 1.x version is
compared numerically, not as a 0.x minor release. None of the new versions
enters a verified or certified table. CPU and Fake-engine tests are not qualification.

For `api: decisions`, llama.cpp v0.7.0 or newer is required. MiniCPM OCR
decision models are unsupported: their two-image binary OCR contract does
not match Keystone's fixed text readiness and wake probe. Ordinary choice
models retain that probe and still need live qualification. Tunnel options
`--connect` and `--connect-code`, and router option
`--models-memory-margin`, are refused.

The 1.0.0 boundary keeps the context, slot count, cache-reuse and reasoning
defaults, but tightens `--cors-origins localhost` to the request's own host
and port, rather than any localhost origin, and blocks
private-address media URLs by default. Keystone already fixes its context,
slots, host cache, UI and CORS settings. Version 1.1.0 replaces the built-in
UI with Llama Chat, still disabled by Keystone. See the
[option-by-option audit and live rows owed](../design/adr/0029-llamacpp-engine.md#amendment-a2-of-2026-12-01-v100-and-v110-source-audit).
Extra shards, private-URL and tool-authentication bypasses, browser agent
mode and dynamic on-disk lookup caches are refused. `--moe-cache-cpu-share`,
`--tts-lang` and `--tts-voice` remain ordinary engine arguments.

The audit also closes hidden cache/source/proxy and request-dump inputs,
even if a profile approved their names: Hugging Face cache/endpoint
overrides, HTTP proxy variables, router child commands, MoE trace files and
invalid-output benchmark switches, embedding/grammar/speculation debug
logs, and secondary backend device/library/cache/plugin overrides.
`GGML_OPENVINO_*` is refused as a family. Ordinary CUDA kernel tuning still
works with host approval. The amendment records all new, removed and
renamed environment inputs and their source locations.

### A llama.cpp deployment

<!-- include: ../examples/deployment-llamacpp.yaml -->

`model` is a directory under your models directory holding one GGUF model: one
`.gguf` file, or the shards of one split model. With several, name the one to
serve in `engine_config.llamacpp.gguf_file`, a path inside the directory; a
vision model's projector goes in `engine_config.llamacpp.mmproj_file`.

The settings llama.cpp takes from the deployment:

| Setting | What it does | Default |
|---|---|---|
| `engine_config.context_length` | Each request's window, in tokens. Required. At most the model's training context. | none |
| `engine_config.max_concurrent_requests` | How many requests llama.cpp decodes together (its slots). | 4 |
| `engine_config.kv_cache_dtype` | The KV cache type: `f32`, `f16`, `bf16`, `f8_e4m3` (1.0.0+), `q8_0`, `q4_0`, `q4_1`, `iq4_nl`, `q5_0` or `q5_1`. FP8 model/backend restrictions remain llama.cpp's. | `f16` |
| `engine_config.llamacpp.n_gpu_layers` | How many layers run on the GPU, or `all`. | `all` |
| `engine_config.llamacpp.gguf_file` | The GGUF file to serve, when the directory holds several. | the only one |
| `engine_config.llamacpp.mmproj_file` | A vision model's projector. | none |
| `engine_config.llamacpp.ple_file` | An external per-layer embedding / Engram table shard (`--ple`) inside the checkpoint directory. | none |

Every slot gets the full window: Keystone starts llama-server with
`--ctx-size` set to the window, rounded up to a multiple of 256, times the
slots, and `--no-kv-unified`, so 8192 tokens and 4 slots are a 32768-token
cache split four ways. Status shows the slots:

```text
Streams up to 4 requests decoded together (Keystone default)
```

Without `resources` or `memory.request`, Keystone reads the GGUF header and
derives the memory: the GGUF files, the KV cache of every slot and a margin.
For Qwen3-4B Q4_K_M with 8192 tokens and 4 slots on a 16 GiB laptop GPU it
derived 8.3 GiB of GPU memory; llama-server used 7.2 GiB at its peak and
while it ran (2.3 GiB of weights, a 4.5 GiB KV cache, which is the figure
Keystone computed, and its compute buffers). Models whose cache Keystone cannot
size from the header (sliding-window, recurrent, hybrid and MLA attention,
embedding and encoder models), or a draft model's own context
(`--spec-type draft-*`, `--model-draft`), need explicit budgets. Where the
cache can be sized, a declared `memory.kv_cache`, `memory.request` or
`resources` that leaves less room for it than llama-server allocates at start
is refused, naming the field. A draft model counts with all of its shards;
one Keystone cannot count, outside the approved directories or with a shard
missing, is refused.

### CPU-offloaded weights and cache

For a new built-in llama.cpp deployment, placement settings require a
declared budget: `engine_config.memory.request`,
`engine_config.memory.kv_cache`, or `resources`. If none is present,
Keystone refuses before checkpoint hashing, downloading or engine start with
`llamacpp_split_memory_unsupported`, naming the setting. This covers any
numeric `engine_config.llamacpp.n_gpu_layers` (including zero),
`--override-tensor`, `--cpu-moe`, `--n-cpu-moe`, `--n-cpu-ffn` and
`--no-kv-offload`, whether in deployment arguments or fixed engine-profile
arguments. These settings prevent automatic sizing even when a particular
value or model would not actually move memory to the CPU.

Declare any one of those budgets to pass this offline check; the usual
host and checkpoint sizing checks still apply. A numeric GPU-layer count
needs a budget even if it may cover every layer. It is never converted into
a percentage of weight bytes. `n_gpu_layers: 0` is CPU-only, not a CPU/GPU
split; it follows the same budget rule and still claims a device. Leave
`n_gpu_layers` at `all` for automatic all-GPU sizing.

On unified memory, GPU and CPU allocations share one pool.
`resources: {gpu: 7GiB, ram: 12GiB}` reserves their sum, 19 GiB, in that
pool. A placement setting with a declared budget is accepted as before,
subject to the existing sizing bounds.

On a discrete GPU, the declared GPU and RAM figures charge separate
domains, but the built-in sizing bound still requires the GPU allocation
to hold the whole model. CPU-placement settings with a budget remain
accepted with a note: the card is reserved for the whole model, and host
memory for the CPU part is counted only through `resources.ram`, not
through `engine_config.memory.*` alone. This also applies to CPU-only
`n_gpu_layers: 0`. If the existing whole-model bound fails, the new deployment
is refused after its first checkpoint measurement, not during offline
validation or before hashing. `llamacpp_split_memory_unsupported` explains
both remedies: raise the GPU budget so it holds the whole model, or use a
[custom engine with measured GPU and RAM resources](#example-llamacpp-cpu-offload)
for a real CPU/GPU split.
For deployments with a placement setting, the web fit preview does not
substitute repository totals or previously recorded whole-checkpoint bytes
for the selected GGUF files' loaded size. Without those exact facts, it
reports the fit as unknown.

Without a budget, declare one for built-in sizing, or use the custom-engine
path for a real split.
Existing accepted revisions retain their accepted rules; these early checks
do not make stored deployments unreadable.

llama.cpp has no way to free its memory while it runs, so a llama.cpp model
does not park, as TensorFold does not: `keystone park deployment` refuses it,
and a deployment asking for `residency: deep` or `host_backed` is refused
`capability_missing`. When Keystone needs the memory, or the model sits idle
past `ready_idle_timeout`, it waits for the model's requests to finish,
stops llama-server and starts it again on the next request. Stopping took half
a second and released all of the GPU memory; starting again took about two
seconds for a 2.3 GiB model.

Refused for llama.cpp, with the reason:

- `engine_config.dtype`, `quantization`, `cuda_graphs`, `trust_remote_code: true`
  and `language_model_only: true`: a GGUF model carries its own types and
  llama.cpp runs no model code.
- Conflicting draft declarations: declare a pinned or local draft checkpoint
  with `model.draft` (optionally naming `engine_config.llamacpp.draft_gguf_file`
  for multi-file repositories; Keystone renders `--model-draft`), or pass raw
  `--model-draft` in `extra_args` with approval below — not both.
- A request with `cache_salt` (`cache_salt_unsupported`): llama.cpp's prompt
  cache cannot be split by it.
- Options Keystone renders or keeps off, in any spelling ([Engine
  options](engine-flags.md#llamacpp-v060)), and `--name=value`: llama-server
  takes `--name value` only.
- Engine variables llama-server reads as options, as its port and routes, as
  its devices or as locations: `LLAMA_ARG_*`, `LLAMA_SERVER_*`, `AIP_*`,
  `LLAMA_API_KEY`, `MTMD_BACKEND_DEVICE`, `HF_TOKEN`, the ggml device variables
  (`GGML_CUDA_DEVICES`, `GGML_CUDA_ENABLE_UNIFIED_MEMORY`,
  `GGML_VK_VISIBLE_DEVICES`, `GGML_BACKEND_PATH` and the like), `LLAMA_CACHE`,
  `XDG_CONFIG_HOME` and `HOME` (`engine_env_reserved:<name>`), even when
  `approved_env` lists them.

Options that read files, such as `--model-draft`, `--lora` or
`--chat-template-file`, need approval when you add the engine, with the
directories they may name:

```bash
keystone engine add ~/llama.cpp/build/bin/llama-server --name llamacpp-draft \
  --approve-option=--model-draft --approve-path /srv/drafts
```

llama-server listens on loopback with no key, reached only through
Keystone's endpoint, which checks your API key. Its `/metrics` and `/slots`
pages tell Keystone when it is idle and how loaded it is; status lists those
pages as the deployment's unauthenticated loopback surface.

Each answer carries llama.cpp's `timings` object unchanged, and Keystone's
figures (`prefill_ms`, `decode_tokens_per_second`, `cached_tokens`,
`ttft_ms`) come from it ([Requests](requests.md)). Tool calls and
`reasoning_content` come from the model's chat template, with no parser to
choose.

llama.cpp has run on a discrete NVIDIA GPU so far; a GB10 has not run it yet.

## Custom engines

A custom engine registration describes an executable whose launch or API contract
Keystone's built-in integrations do not cover. You write down how to start it in
a manifest, and Keystone runs it, sends it requests, counts its memory and keeps
its log, as for any engine.

This differs from a [custom build](#custom-builds) registered through a built-in
engine path: there Keystone still builds and checks the engine's command line.
Custom-engine registration can also run a patched variant of a major engine,
such as vLLM serving the extraction `fields` contract. Its options are unknown to
Keystone, so the command in the manifest runs as written, and a deployment cannot
add to it. Renaming a built-in profile alone does not add API support.

### The manifest

A manifest is a YAML file of at most 64 KiB. An unknown field is refused.

```yaml title="basal-serve.yaml"
kind: custom_engine
schema_version: 1
api: decisions
version: "2.2.0"
args: [--mode, eager, --host, "{host}", --port, "{port}", --model, "{model_dir}"]
health: /health
```

| Field | What it holds | Required |
|---|---|---|
| `kind`, `schema_version` | `custom_engine` and `1`. | yes |
| `api` | What every deployment on the engine serves: `chat` (`POST /v1/chat/completions`), `decisions` (`POST /v1/systemone`, `questions`), `embeddings` (`POST /v1/embeddings`), `extractions` (`POST /v1/systemone`, `fields`; [Extraction models](deploy.md#extraction-models)) or `videos` (`POST /v1/videos`; [Video models](deploy.md#video-models)). | yes |
| `field_types` | Non-empty, distinct types from `text`, `number`, `date`, `time`, `datetime`, `duration`, `list`, `estimate`, `forecast`. Required for `extractions`, refused for other APIs (`custom_manifest_invalid`). Stored in this canonical order; changing the set changes the digest and creates a new profile. `list` covers text, number and date items. | only extractions |
| `inputs` | Accepted input kinds: for `extractions`, an optional non-empty subset of `text`, `image`, `pdf` (defaults to all three); for `videos`, a required non-empty subset of `text`, `image`, `audio`, `video`. Refused for other APIs (`custom_manifest_invalid`). Stored in canonical order and included in the manifest digest. | required for videos; optional for extractions |
| `max_concurrent_jobs` | Maximum simultaneous video jobs per deployment, from `1` to `16` (default `1`). Allowed only for `api: videos`, refused for other APIs (`custom_manifest_invalid`). | no (videos only) |
| `args` | The whole argument list after the executable, with placeholders (below). | yes |
| `version` | A version string, shown as the engine's version. Without it the engine shows `unversioned`. Keystone never runs the program to ask. | no |
| `environment` | An absolute directory to fingerprint in place of the default ([Fingerprint and drift](#fingerprint-and-drift)). | no |
| `env` | Variables for every launch, `{NAME: value}`; values may use placeholders. | no |
| `health` | A path on the engine's own port, such as `/health`, that must answer 200 before Keystone checks the model. Required for `api: videos`. | required for videos; optional otherwise |
| `idle` | A path on the engine's own port that says when the engine has no running and no waiting requests: `url`, with `gauges` (Prometheus gauge names) or `json` (field paths in a JSON object), not both ([Cancelled requests](#cancelled-requests)). | no |

An `idle` entry reads like this:

```yaml
idle:
  url: /metrics
  gauges: [requests_running, requests_waiting]
```

`args` runs directly, never through a shell: there is no `$VARIABLE`, `~` or
quoting inside it. A placeholder is the only substitution, and its value stays
one argument, or part of one, even when it holds spaces.

| Placeholder | Value | Required |
|---|---|---|
| `{host}` | `127.0.0.1`, always | yes |
| `{port}` | the engine's own loopback port, from `resource_policy.endpoint_port_range` | yes |
| `{model_dir}` | the absolute path of the deployment's model directory (one under your models directory, or one Keystone downloaded) | yes |
| `{served_name}` | the model name Keystone sends in each request's `model` | no |
| `{context_length}` | the deployment's `engine_config.context_length` | no |
| `{api_key}` | a key Keystone makes for each launch ([The engine key](#the-engine-key)) | no |

`{{` and `}}` are literal braces: `'{{"port": {port}}}'` becomes
`{"port": 8101}`. Quote every value that starts with a placeholder in YAML:
`[--port, {port}]` is read as a YAML mapping, not as text, so write
`[--port, "{port}"]`.

`engine add` refuses the manifest with `custom_manifest_invalid` for an unknown
placeholder, a missing `{host}`, `{port}` or `{model_dir}`, a placeholder in
`health` or `idle`, `{api_key}` anywhere but `args` and `env` values, a `health`
or `idle.url` that is not a path, or an `environment` that is not an absolute
directory. A deployment on an engine that uses `{context_length}` must state
`engine_config.context_length`, or it is refused
`custom_placeholder_unset:context_length`. A deployment cannot add options to
the command through a value either: a first route (the served name) or a model
path that starts with `-` or holds a control character is refused
`custom_value_invalid:served_name` or `custom_value_invalid:model_dir`.

New custom-engine manifest versions must contain visible text within 1–128
bytes of printable ASCII (U+0020–U+007E). Spaces, `+` build metadata and other
printable punctuation are allowed; the error names `version`, the offending
character and the rule. This check runs before registration on every role.

Already-registered manifests keep the previous non-blank, bounded, controls-free
version rule. Standalone keeps loading them after an upgrade. A host skips a
registration whose publication values the server would refuse, warning with its
name, engines file and the instruction to remove and register it again with an
ASCII version. The current server accepts visible Unicode display fingerprints
within 256 bytes (installation versions within 128 bytes), but refuses control,
format, invisible, private-use, unassigned and non-ASCII separator characters.
`keystone validate config --file host.yaml` and host startup check handwritten
profile names, fingerprints and publication counts before connecting.

Upgrade the server first. An older server may still deny the whole session for
an existing Unicode version; 0.2.0-rc servers also refuse installation versions
containing spaces. The same-minor version gate allows a newer host to connect
to those servers. Before using such a server, remove and re-register the engine
with a space-free ASCII version. `+` build metadata is supported by 0.2.0 servers.
A peer that bypasses the local checks can still have its whole session denied
for malformed publication data; per-profile rejection is not supported.

Diagnostic labels cannot invalidate a host's publication: unsafe process names
show `unprintable name`, and unsafe cgroup paths show
`cgroup_v2:unprintable_path`. An unsafe
state-directory label belonging to another Keystone role is omitted. New producers
keep PIDs and memory byte counts. The server drops invalid optional outside-process
evidence and blanks invalid memory-source strings from older hosts on attach,
republish and refresh, accepting the remaining inventory.

The manifest's `env` needs no approval, but a name Keystone sets itself is
refused (`engine_env_reserved:<name>`, [the list](../operations/configuration.md#engine-environment)).
The engine starts with a closed environment: `PATH` is the executable's
directory and then the system directories, `HOME` and `CUDA_VISIBLE_DEVICES`
come from Keystone, and `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` are set,
since Keystone downloads models and the engine does not. `DO_NOT_TRACK=1` is
set too, unless the host allows engines to report their usage
([`engine_telemetry`](../operations/configuration.md#engine-usage-reporting)).
Then come the
manifest's variables, the engine's (`--env`) and the deployment's
(`engine_config.env`, approved with `--approve-env`), each winning over the one
before.

### Add a custom engine

```bash
keystone engine add --custom ~/basal-2.2.0-venv/bin/basal-serve --name basal-serve \
  --manifest basal-serve.yaml
```

`--name` is required. The executable must be an executable file
(`engine_not_found` otherwise). `engine add` runs nothing: before it writes
anything, it prints the executable, the argument template with its
placeholders, the API, the version, the variable names with where each comes
from, the directory it fingerprints with the Python interpreter and the digest,
the idle signal and the engine key, then asks
`register this custom engine? [y/N]`. Only `y` or `yes` registers it; any
other answer writes nothing (`declined`). Without a terminal, pass `--yes`, or
the command is refused `not_interactive`. No other `engine add` asks.

`--env`, `--approve-env` and `--drift warn|refuse` work as for every engine
([Engine variables](#engine-variables)). The options that shape a known
engine's command (`--arg`, `--approve-option`, `--approve-path`,
`--allow-remote-code`) are refused with `--custom`, as is an installation
path beside it, and `--deep-park enabled` is refused `capability_missing`.
`keystone engine detect` never lists a custom engine.

Only `keystone engine add` on the machine itself adds a custom engine, run by
the role's user or root; no server command or management request can, so only
the machine's administrator decides what runs there. A server shows what runs:
`keystone list engines --json` includes each custom engine's manifest (the
executable, the argument template, the variable names with where each comes
from, the idle signal and the API), and `keystone inspect deployment <name>
--effective-config` shows the command with the engine key hidden.

The engine is saved in `custom-engines.yaml`, beside `engines.yaml`, with the
same revision line; `engines.yaml` takes no custom engine. A name is unique
across both files and the role's own document (`profile_exists`). The manifest
is copied in with its digest, so editing your manifest file later changes
nothing: to change the command, run `keystone engine remove` and add the engine
again. A Keystone older than 0.1.6 does not read `custom-engines.yaml`: after a
downgrade the custom engines are gone and every other engine keeps working.
A custom engine can also be written into the role's own document
([Settings](../operations/configuration.md#custom-engines)).

### Fingerprint and drift

Keystone fingerprints the executable and what it runs with. For an executable in
a virtual environment's `bin` (the directory above it holds `pyvenv.cfg`), that
is every file of the environment, its `site-packages` included, and the Python
interpreter it runs, wherever that lives. Otherwise it is the executable
alone. A Python console script such as `basal-serve` is a few hundred bytes
that import the environment, so its own digest would pin nothing. The
manifest's `environment` names another directory instead, narrower (one
package) or elsewhere (a prefix the program loads from); the executable and the
interpreter still count.

The first fingerprint reads the whole environment, several GB with PyTorch; later
ones read only the files that changed. Past 100,000 files, 16 GiB or 32
directory levels the engine is `unmeasured`, never refused. The digest
`engine add` shows before you confirm is saved with the engine
(`custom.installation_digest`) and is the one every later measurement is
compared with: if the files changed between the confirmation and the role's
start, the engine starts out drifted rather than taking the new files as its
baseline. Every launch measures again. A different digest is drift: the
machine's status and its event log show it, and the launch is refused
(`installation_drift`) only if you added the engine with `--drift refuse`
(`security.installation_drift: refuse`); by default it warns. A custom engine
and a supported engine on the same executable are fingerprinted separately.
The version shown is the manifest's `version`, or `unversioned`, and every
custom engine lists as `CUSTOM yes`.

### What Keystone keeps and what it refuses

Keystone keeps, as for every engine:

- **The process.** It starts the program in its own process group as the
  role's user, stops it with SIGTERM to the group, and frees its memory only
  once every process has exited. An engine that exits is a failed instance. A
  program that starts a background daemon and exits leaves nothing Keystone can
  own, and fails.
- **The port.** `{host}` and `{port}` give the engine a private loopback
  port; Keystone's endpoint is the only way to it from the network.
- **Requests.** Lookup by model name, your API key, waiting, starting on
  demand, the running-request bound per deployment (32 when unset) and fairness between models.
  A request has the same shape as for any engine: chat completions,
  Keystone's decision request ([Decision requests](requests.md#decision-requests))
  or an embedding request ([Embedding requests](requests.md#embedding-requests)).
- **Readiness** (below).
- **Memory.** You state `resources`; Keystone derives nothing. It watches the
  engine's memory and shows the startup peak (`startup.measured` in
  `keystone status deployment <name> --json`), but it caps nothing inside the
  engine: an engine that grows past what you stated is seen, not stopped.
- **Logs.** The engine's output goes to the launch's private, size-bounded log
  with keys hidden, and the management API returns its end
  ([engine logs](../operations/install.md#engine-logs-and-troubleshooting)).

Keystone refuses:

- **Parking.** A custom engine is `restart_only`, the default. `deep` or
  `host_backed` is refused `capability_missing:deep_park`, and
  `keystone park deployment` refuses it. When Keystone needs the memory, or the
  model sits idle past `ready_idle_timeout`, it stops the engine and starts it
  again on the next request, as for TensorFold.
- **Groups.** A `topology` is refused `group_shape_unsupported:custom`. Several
  `instances` are fine, each its own process on its own port.
- **Sizing.** `resources` is required, as for TensorFold; `engine_config.memory`
  is refused.
- **Engine options from the deployment.** `accept_extra_args`, `extra_args`,
  a draft model and every typed engine field (`dtype`, `quantization`,
  `kv_cache_dtype`, `cuda_graphs`, `trust_remote_code`,
  `max_concurrent_requests`, ...) are refused
  `custom_field_unsupported:<field>`. `engine_config` takes `context_length`
  (used only through `{context_length}`) and `env`.
- **Parsers.** `tool_call_parser` and `reasoning_parser` are refused
  (`custom_field_unsupported:<field>`). A chat engine that parses tool calls
  does it with its own options, in the manifest.
- **`cache_salt`.** A chat request with `cache_salt` is refused
  `cache_salt_unsupported`: Keystone cannot know the engine honours it.
- **Engine figures.** There are no per-request engine figures (`prefill_ms`,
  decode speed, cached tokens) and no load reports. `ttft_ms` is Keystone's own,
  the engine's `usage` passes through, and Keystone picks an instance by its own
  count of running requests.

A deployment's `api` must be the manifest's: a mismatch is refused with
`capability_missing:<requested-api>` (`chat`, `decisions`, `embeddings`,
`extractions` or `videos`). For a decision, embedding, extraction or video model, a
`topology` or a parking `residency` is refused by that model kind's rules
first, with their message ("runs on one machine", "restarts instead of
parking", "runs on one GPU of one machine"). An embeddings custom engine
gets the same [checks](deploy.md#checks-and-live-rows) as other embedding engines.

### Readiness

A custom engine is ready when, in order, its port accepts a connection, its
`health` path (when the manifest has one, and always for `videos`) answers 200,
and for synchronous APIs the model answers the same check as on any engine: a
short chat request for `chat`, the fixed decision for `decisions`
([Decision models](deploy.md#decision-models)), the fixed embedding for
`embeddings` ([Embedding models](deploy.md#embedding-models)), or the fixed
extraction of the declared types using a declared input kind (text preferred,
otherwise a fixed image or PDF source) for `extractions`
([Extraction models](deploy.md#the-readiness-extraction)), sent with the served
name and the engine key when there is one. For `videos`, Keystone skips a
synthetic render probe during startup and moves directly from the required
`health` check to the loopback listener check. The engine's own
`/v1/models` is not read; its shape differs from program to program. Without
`timeouts.initialize`, the start gets the bound Keystone derives for every
engine; a program that loads slowly may need a longer one.

### The listener check

Since Keystone cannot check the program's options, it checks the one that
matters most after the fact. Once the model passes its check, and before any
request reaches it, Keystone lists the TCP ports the engine's processes listen
on. A listener on any address but `127.0.0.1` or `::1` stops the engine, and
the start fails `custom_listener_exposed`, naming the address and port. The
check runs again whenever the machine proves the engine still runs, after a
reconnect or a Keystone restart. A port opened and closed again before the check,
or opened later, is not seen: the check narrows the exposure, it does not
prove there is none. A program that listens on every interface by default
needs `--host` and `"{host}"` (or its own option for the address) in `args`.

### The engine key

Without `{api_key}` the engine has no key and listens on loopback
unauthenticated: any local process on the machine can reach its port, as with
llama.cpp and TensorFold. `keystone engine list` shows `ENGINE KEY none`.

With `{api_key}`, Keystone makes a new key for every launch, puts it where the
placeholder is, and sends it as `Authorization: Bearer <key>` with every
request, check and idle reading; the log hides it. Put it in `env` when the
program reads a key from a variable:

```yaml
env: {MY_ENGINE_KEY: "{api_key}"}
```

An argument is visible to every local user in the process list
(`/proc/<pid>/cmdline`); a variable is not. `engine add` warns when the
manifest puts the key in `args`.

### Cancelled requests

When a client hangs up, a request runs past its deadline, or the engine
answers with an error, the engine may still be working on the request.
Keystone keeps the request's memory counted as in use until the engine shows it
stopped. Known engines show it through their counts of running and waiting
requests; a custom engine shows it only through `idle`. With `idle`, Keystone
reads the path after the hang-up and counts the request finished once every
named gauge or field reads 0 (or `false`). A missing, malformed or failing
reading never counts as idle. A reading counts only for a request the engine
had answered before it was cut (part of its answer, or its error); one cut
before that may not have reached the engine's queue yet, and settles at the
next stop or restart as below, whatever the engine
([When a request is cut short](requests.md#when-a-request-is-cut-short)).

Without `idle`, nothing shows that the engine stopped working on the request,
and some engines do not: basal finishes a decision whose client has gone. So
the request stays counted until the engine's next stop or restart, whether you
stop it, it sits idle past its timeout, or Keystone switches to another model,
and until every one of its processes has exited. Until then its memory, and the
engine's, stays held. The request no longer takes one of the deployment's
running requests, so new requests are not held back, and stopping or switching
does not wait for it: the stop itself settles it. `keystone status deployment
<name>` shows them in one line per instance, under the instance table, when
there are any:

```text
Instance 0  cancelling: 2 (settles at the next stop or restart: the engine reports no idle signal)
```

or, with `idle`, `Instance 0  cancelling: 1 (settles on the engine's idle signal)`,
or, when some were cut before the engine answered them,
`Instance 0  cancelling: 3 (2 settle on the engine's idle signal; 1 at the next stop or restart: cancelled before the engine answered)`.
With `--json`, each instance has `requests.cancelling`,
`requests.cancelling_settles` (`idle_signal` or `stop`), and how many of them
settle each way, `requests.settle_when_idle` and `requests.settle_at_stop`.
`keystone engine list` shows each custom engine's `IDLE SIGNAL`, or `none`.

### What Keystone cannot promise

Keystone turns off request logging for its built-in engines and starts every
engine with [offline model loading](../operations/configuration.md#offline-model-loading)
enabled. A vLLM or SGLang launch whose model directory has no config file or
no tokenizer file is refused by name before anything starts
(`source_incomplete:config`, `source_incomplete:tokenizer`,
[what the source must hold](../operations/configuration.md#what-a-vllm-or-sglang-source-must-hold)).
For a custom
engine, check its manifest and what the program does. basal's `--log-decisions <file>`
would write every request's answer to a file, and its `--mcp on` adds a route
with no authentication on the engine's port. `HF_HUB_OFFLINE` and
`TRANSFORMERS_OFFLINE` stop the Hugging Face libraries from downloading, but a
program can fetch in other ways. The engine log is still hidden from other
users and has keys removed.

### Example: llama.cpp CPU offload

For a real CPU/GPU split on a discrete card, register the same `llama-server`
binary as a custom engine so Keystone uses your measured split instead of
built-in whole-model GPU sizing. This example keeps MoE experts in system
RAM and the remaining layers on the GPU. The model directory must contain
`model.gguf`; change that filename in the manifest if needed.

Save this as `llamacpp-split.yaml`:

```yaml
kind: custom_engine
schema_version: 1
api: chat
args:
  - --host
  - "{host}"
  - --port
  - "{port}"
  - --model
  - "{model_dir}/model.gguf"
  - --alias
  - "{served_name}"
  - --ctx-size
  - "{context_length}"
  - --parallel
  - "1"
  - --n-gpu-layers
  - "999"
  - --cpu-moe
  - --no-webui
health: /health
```

```bash
keystone engine add --custom ~/llama.cpp/build/bin/llama-server \
  --name llamacpp-split --manifest llamacpp-split.yaml
```

Review the printed command and confirm registration. Then save
`deployment-split.yaml`:

```yaml
schema_version: 1
kind: deployment
name: split-model
engine: llamacpp-split
model: split-model
residency: restart_only
devices: [{id: gpu0}]
resources: {gpu: 7GiB, ram: 12GiB}
engine_config:
  context_length: 4096
```

```bash
keystone deploy model --file deployment-split.yaml
```

The 7 GiB GPU and 12 GiB RAM values illustrate the two-domain declaration;
they are not measured requirements or a certified recipe. Replace both with
measurements for your checkpoint, context, slots and engine build, including
startup peaks and headroom. On a discrete GPU they reserve separate memory
domains; on unified memory they reserve their sum. Keystone derives no custom
engine budget and does not cap the engine's memory. Put all llama.cpp options
in the manifest, not the deployment's `extra_args` or `llamacpp` settings.
This manifest has no idle signal, so cancelled work settles at the next stop
or restart ([Cancelled requests](#cancelled-requests)).

### Example: basal decision models

basal's `basal-serve` serves the basal-2.0 and basal-omni-1.0 decision models
on `POST /v1/systemone`. The basal-omni models run only in basal's own
`--mode eager`, which no supported engine serves, so `basal-serve` 2.2.0 runs
as a custom engine, installed in a virtual environment, `~/basal-2.2.0-venv`.

The manifest is `basal-serve.yaml` from [The manifest](#the-manifest), added
with the command in [Add a custom engine](#add-a-custom-engine). Keystone
fingerprints `~/basal-2.2.0-venv` (it holds `pyvenv.cfg`) and its interpreter.
basal listens on every interface unless told otherwise, so `--host "{host}"`
matters. It has no key option, so there is no `{api_key}`: it listens on
loopback unauthenticated. It reports no running or queued count (its `/health`
always answers `ok`), so there is no `idle`, and a cancelled decision stays
counted until the next stop or restart. `--media on` is left out: basal reads
images and audio from a `media` field, which Keystone's decision request does
not carry. basal's other request extensions (`lang`, `detail`, `facts`,
`think`, the `multi`, `act` and `tool` question types) are refused
`invalid_request` before they reach it.

A deployment, with the model's repository (its `basal.json` and calibration
files included) in `basal-omni-1.0-max` under your models directory:

```yaml title="basal-omni-max.yaml"
name: basal-omni-max
engine: basal-serve
model: basal-omni-1.0-max
api: decisions
resources: {gpu: 32GiB, ram: 8GiB}
```

basal states about 24 GB of GPU memory for basal-omni-1.0-max in bf16 and
about 16 GB for basal-omni-1.0-mini. The `resources` above leave room until
the first start: then set them from the measured peak
(`keystone status deployment basal-omni-max --json`, `startup.measured`).
Keystone starts, with the closed environment:

```text
/home/me/basal-2.2.0-venv/bin/basal-serve --mode eager --host 127.0.0.1 --port <port> \
    --model /home/me/models/basal-omni-1.0-max
```

basal opens its port once the model is loaded, `/health` answers 200, the
fixed decision comes back with probabilities that sum to 1, the listener check
finds one listener on `127.0.0.1`, and requests are let in.

<!-- live: CE1-CE4 -->

**basal answers every failure with HTTP 422.** A malformed request and an
engine failure (out of memory, an internal error) both come back as 422 with a
JSON body, so Keystone passes either on as `engine_rejected`, a rejected
request, and counts the request as answered. When a request you believe valid
is rejected, read the end of the instance's engine log
([engine logs](../operations/install.md#engine-logs-and-troubleshooting)) to
tell the two apart. A basal release that reports its running and queued
requests can be given an `idle` entry in a new manifest, with no Keystone
change.

### Example: a patched extraction engine

Extraction is an engine capability, not a model-specific server integration.
A patched or custom variant of vLLM, SGLang, llama.cpp or TensorFold
may serve typed `fields` at `POST /v1/systemone` through custom-engine
registration. Current built-in engine paths refuse `api: extractions` with
`capability_missing:extractions`; native support requires a qualified amendment.
This example assumes an already-installed patched vLLM executable that implements
the declared field types and accepts vLLM's `serve` options. It is not an engine
installation recipe or a claim of native support.

```yaml title="vllm-extraction.yaml"
kind: custom_engine
schema_version: 1
api: extractions
field_types: [text, number, date, time, datetime, duration, list, estimate, forecast]
inputs: [text, image, pdf]
args: [serve, "{model_dir}", --host, "{host}", --port, "{port}", --served-model-name, "{served_name}", --max-model-len, "{context_length}"]
health: /health
```

Register that patched executable with the existing custom-engine command:

```bash
keystone engine add --custom ~/venvs/vllm-extraction/bin/vllm \
  --name vllm-extraction --manifest vllm-extraction.yaml
```

The confirmation shows `field_types` and effective `inputs` beside `api`, so
the administrator approves both output types and input support. Discovery shows
the input kinds as `keystone.inputs`; undeclared kinds are refused before activation.
Readiness is not live qualification of every declared input kind.
**Before downgrading** to a release without extraction
support, remove every extraction engine with `keystone engine remove`.
Older releases strictly read `custom-engines.yaml` and refuse the whole
file if a manifest contains `field_types`, preventing role startup.

Keystone fingerprints the executable, environment and interpreter. The manifest
passes loopback `{host}`, the assigned `{port}`, the checkpoint directory,
served name and context length directly, never through a shell. This example has no
`{api_key}` or `idle`: the engine listener is unauthenticated on loopback,
and a cancelled request stays charged until verified stop or restart.
The outer inference endpoint still requires Keystone's API key.
A request cut before its whole answer settles only at verified stop, even
if another extraction manifest supplies an idle signal. That signal can
settle complete engine error answers; without it they also wait for stop.

```yaml title="extractor.yaml"
name: extractor
engine: vllm-extraction
model: example/extractor
api: extractions
resources: {gpu: 16GiB, ram: 8GiB}
engine_config: {context_length: 8192}
```

The context length and resources are illustrative, not measured limits or
requirements. The local checkpoint must be under your models directory; choose
a context supported by the engine and checkpoint and resources that cover its
measured peak. The launch's argument shape is:

```text
/home/me/venvs/vllm-extraction/bin/vllm serve /home/me/models/example/extractor \
    --host 127.0.0.1 --port <port> --served-model-name extractor --max-model-len 8192
```

The port, `/health`, the fixed extraction of every declared type and the
listener check must pass before requests are admitted. Extractions are
restart-only on one machine, with no `topology`, parsers, parking or
LMCache; the host needs `custom_engines` and `extractions`.
`field_types` declares output types, not text-only or media input capabilities.
There is currently no manifest declaration for supported inputs. A text-only
engine must reject unsupported image input itself; router acceptance of the
request shape does not establish engine support. The fixed readiness probe is
text-only and does not qualify image or PDF handling.

CPU and fake-engine tests do not qualify an engine or checkpoint. Live
qualification must cover the actual patched installation and the extraction
contract.

### Example: a custom video engine

Built-in engines refuse `api: videos` with `capability_missing:videos`. To run
a local video generator (such as an avatar or diffusion pipeline), wrap it in a
small loopback HTTP server that implements:

- `GET /health` -> HTTP `200` when ready to accept jobs
- `GET /idle` -> HTTP `200` JSON such as `{"busy": false, "active_jobs": 0}`
- `POST /v1/videos` -> accepts `application/json` or `multipart/form-data`,
  returns HTTP `202` with `{"id": "<engine-job-id>", "status": "queued"}`
- `GET /v1/videos/{id}` -> returns `{"id": "...", "status": "queued|in_progress|completed|failed|cancelled", "progress": 0..100}`
- `GET /v1/videos/{id}/content` -> streams the finished `video/mp4` bytes
- `DELETE /v1/videos/{id}` -> stops an active render (and its child processes)
  and deletes the engine's temporary job directory

The repository includes a runnable Python reference adapter, manifest and
deployment file under `docs/examples/custom-video-engine/`. Register it with
`keystone engine add --custom`:

```bash
keystone engine add --custom /path/to/docs/examples/custom-video-engine/server.py \
  --name custom-video-demo \
  --manifest docs/examples/custom-video-engine/manifest.yaml
```

The manifest passes `{api_key}` in `env` (`VIDEO_API_KEY`) rather than `args`,
so local users cannot read the per-launch key from the process list. After
Keystone copies a completed MP4 into its private staging directory, it sends
`DELETE /v1/videos/{engine_job_id}` to the custom engine and releases the GPU
hold right away, so another model can start while clients download the video
from Keystone ([Video requests](requests.md#video-requests)).

## LMCache

[LMCache](https://github.com/LMCache/LMCache) keeps the KV cache of recent
prompt prefixes in host RAM, outside the engine. Keystone runs it as a private
server for each model instance, started and stopped with it, so a model that
wakes from a park, or restarts, can answer a prompt that begins like an
earlier one from that cache instead of recomputing it.

**What runs.** Each instance of a deployment that uses LMCache gets its own
`lmcache server`, from the engine's own environment, as a Keystone-owned
process:

- listening only on loopback, on two ports Keystone takes from the host's
  `endpoint_port_range`; a server found listening anywhere else is stopped
  and the model runs without it;
- with a pool of host RAM (by default sized to hold one full context of the
  model, below; `lmcache_pool` to state a size) allocated when it starts,
  evicting least recently used entries, and no disk, remote or peer tier;
- with an environment of `PATH`, `HOME` and the instance's GPU only, and its
  script API off;
- writing its output to its own log beside the engine's, through the same
  redacting writer.

The engine connects to it: vLLM through LMCache's `LMCacheMPConnector`
(Keystone renders `--kv-transfer-config` with the connector's module path and
`autostart: false`), SGLang through `--enable-lmcache --lmcache-config-file`
(a private file holding only the server's address and, for a parking model,
its transfer mode). The in-process `LMCacheConnectorV1` is never used: it
ignores `cache_salt`.

**Transfer modes.** A model that parks (`deep` or `host_backed`) uses
engine-driven transfer: the server runs with
`--supported-transfer-mode engine_driven`, the engine's connector with
`lmcache.mp.mp_transfer_mode: engine_driven`, and the engine copies each
chunk of KV through host memory to the server, which never maps the engine's
GPU memory. A park therefore releases the engine's KV, and the memory a wake
allocates is what the next copy reads. A `restart_only` model keeps LMCache's
default, LMCache-driven transfer, where the server maps the engine's KV
through CUDA IPC (and, after a restart-park, can keep the stopped engine's
KV, which Keystone counts; see [parking](parking.md#parking-with-lmcache));
it moves to engine-driven transfer once the live rows measuring its cost and
its restart-parks pass.

**Which engines.**

| Engine | LMCache |
|---|---|
| vLLM 0.32.0 or newer | yes |
| vLLM 0.31 and older | off: "LMCache needs vLLM 0.32.0 or newer" |
| SGLang 0.5.22 or newer | yes, for chat deployments |
| SGLang, a decision deployment or `--disable-radix-cache` | off: `engine_unsupported` (below) |
| SGLang before 0.5.22 | off: "LMCache needs SGLang 0.5.22 or newer" |
| llama.cpp, TensorFold | off: the engine has no LMCache integration |
| any engine, an embedding deployment | off: `embeddings_unsupported` |
| custom engine | off: Keystone does not render options for it |

vLLM 0.32.0 and SGLang 0.5.22 with LMCache 0.5.6 are the qualified versions
(measured on a GB10); a newer engine or a later LMCache 0.5.x is used when
the launch-time check below passes, and is not qualified until a live run
covers it. A deployment with a `topology` across machines runs without
LMCache. A model on several GPUs of one machine runs without it under
`lmcache: auto` (`multi_gpu_unqualified`), and as an uncertified setup under
`lmcache: required`.

**Parking: the certified table.** A model that parks (`deep`, or
`host_backed` on a discrete GPU) uses LMCache by default only on a
combination certified live: an engine version, the checkpoint's
`model_type`, the GPU as `nvidia-smi` names it, and the residency. Rows come
from live runs on the GB10 (`deep`) and on one discrete GPU (`host_backed`);
only dense models with full attention can be listed, since LMCache 0.5.6's
engine-driven transfer refuses sliding-window, recurrent and indexer layers.

This release certifies no combination yet: the live runs that add rows have
not run. Until a row lists its combination, a parking model runs without
LMCache (`park_unqualified`), and under `lmcache: required` with it,
uncertified.

**Decision deployments on SGLang run without LMCache**, and so does any SGLang
deployment whose arguments state `--disable-radix-cache`: SGLang 0.5.22 fails
with LMCache when its radix cache is disabled, which it always is for the
embedding models that serve decisions
([sgl-project/sglang#45929](https://github.com/sgl-project/sglang/issues/45929)).
Status shows "LMCache off" with reason `engine_unsupported` and the issue,
and `lmcache: required` on such a deployment is refused,
`lmcache_unavailable:engine_unsupported`. This lifts once a SGLang release
with the fix is qualified. A model SGLang disables its radix cache for on its
own fails its first start with LMCache and starts again without it (below).

**Install it in the engine's environment**, then register the engine again
(Keystone never installs it, and it uses only an LMCache that `engine add` saw):

```bash
# vLLM 0.32.0: the published wheel
~/vllm-0.32.0-venv/bin/pip install lmcache==0.5.6
# SGLang 0.5.22 pins torch 2.14.1; build LMCache against it
~/sglang-0.5.22-venv/bin/pip install --no-build-isolation lmcache==0.5.6
keystone engine add ~/vllm-0.32.0-venv --name vllm032
```

**LMCache 0.5.8 and 0.6.0rc1 are source-audited, not qualified.** Register the
engine again after installation so the profile records LMCache's exact version
and package digest. The audit retains the RAM-only configuration, salt isolation
and sleep guards; it does not add a certified parking combination. CPU and
Fake-engine tests are not qualification. See the
[0.5.8 audit](../design/adr/0034-lmcache-by-default.md#amendment-a4-of-2026-12-01-lmcache-058-source-audit)
and [0.6.0rc1 audit](../design/adr/0034-lmcache-by-default.md#amendment-a5-of-2026-12-08-lmcache-060rc1-source-audit).

LMCache 0.6.x serves its request port over gRPC only, so Keystone 0.3.0 and
0.3.1, which start every server with ZMQ, cannot start a 0.6.x server
(`lmcache_unavailable:server_start_failed`). The fix, which chooses the
transport from the registered LMCache version, is on `main` and in no release
yet. The first live row on 0.6.0rc1 (vLLM
0.35.0, one 16 GiB discrete GPU, `host_backed`) answered correctly and hit the
whole stored prompt after each wake, but failed its time and memory bounds: a
32,000-token hit took 33.6 s to first token against 7.7 s without LMCache. See
the [first live rows](../design/adr/0034-lmcache-by-default.md#amendment-a6-of-2026-12-09-lmcache-06x-speaks-grpc-first-live-rows).

LMCache 0.5.8 and 0.6.0rc1 require Python 3.10–3.14.

Do not reuse a wheel built for another torch ABI or replace an engine's torch.
Both 0.5.8 and 0.6.0rc1 build stock CUDA wheels against torch 2.14.0 and CUDA
13.0; SGLang 0.5.23 and 1.0.0 use torch 2.14.1, and vLLM 0.35.0 defaults to CUDA 13.2,
so build from source against the environment's installed torch (without build
isolation and with engine dependency constraints) whenever the ABI differs.
First supply the matching CUDA toolkit and C++ compiler, `ninja`,
`packaging>=24.2`, `setuptools>=77.0.3,<81.0.0`, `setuptools_scm>=8`,
`grpcio==1.78.0`, `grpcio-tools==1.78.0` and `wheel`; preserve the engine's
torch and dependency fingerprint throughout.

There is **no normal dependency-resolved vLLM 0.34.0 or 0.35.0 / LMCache 0.5.x
recipe**: LMCache 0.5.8 caps `opentelemetry-api` at 1.40.0, while vLLM needs at
least 1.45.1. **LMCache 0.6.0rc1** lifts that cap (`opentelemetry-api>=1.20.0`)
and resolves cleanly alongside vLLM 0.34.0 and 0.35.0 (install with
`--prerelease=allow` in `uv` or `--pre` in `pip`, and verify the CUDA 13.0 wheel
live on vLLM 0.35.0's CUDA 13.2 environment or build from source against vLLM's
installed torch). LMCache 0.5.8 remains paired with vLLM 0.33.0 and SGLang
0.5.23 or 1.0.0 (and LMCache 0.6.0rc1 also resolves with SGLang 0.5.23 and
1.0.0). Do not silently alter either package's declared bounds to make
installation succeed.

LMCache 0.5.6 is the oldest release Keystone accepts (it fixes
CVE-2026-105192); later 0.5.x and 0.6.x releases (including `0.6.0rc1`) are
accepted. `engine add` records LMCache's
version and a digest of its files on the profile, and every launch measures it
again: a changed digest is drift, flagged and handled like the engine's
(`security.installation_drift`). An LMCache installed after `engine add` is
not used ("LMCache was installed after the engine was registered; register
the engine again").

**The launch-time check** reads files of the registered environment and runs
nothing. It passes when LMCache is 0.5.6 or a later 0.5.x or 0.6.x release; its package holds
the connector the engine needs, the `lmcache server` entry point and the
server options Keystone renders (the eviction watermark and ratio included);
vLLM's KV transfer configuration accepts a connector module path; and SGLang
declares its LMCache settings and selects its unified LMCache radix cache. For
a parking model it also verifies engine-driven transfer: the server's
`--supported-transfer-mode` offers `engine_driven`, vLLM's LMCache adapter
reads `mp_transfer_mode`, and SGLang's unified connector reads
`lmcache.mp.mp_transfer_mode`. On SGLang the check also verifies that the
request's salt reaches LMCache: SGLang passes `cache_salt` to LMCache's
unified connector, which puts it in the cache key, and SGLang does not use
LMCache's older SGLang adapter (which dropped the salt, LMCache issue 4825).
A release without that path fails the check, and its deployments run without
LMCache until a release has it. A failed check names what was missing.
LMCache 0.5.8 moves its IPC key to `v1/common/custom_types.py`; the check
follows the server's import and validates the canonical salt field and factory,
the identity-backed salt, and both server key conversions. An old compatibility
stub or a damaged new salt path cannot make it pass.
For `deep` and `host_backed` parking it also checks that the engine preserves
the external store. A recognized vLLM preserving path (introduced in
0.34.0rc1 and retained in stable 0.34.0 and 0.35.0) accepts and forwards the sleep query parameter
`reset_connector=false`, drains pending stores and skips the external
connector reset; Keystone sends that parameter only with active LMCache.
SGLang's recognized non-clearing reset (0.5.23 and 1.0.0) ends sessions without
clearing LMCache. Version strings alone do not pass either check.
An older, unrecognized or clearing path runs without LMCache under `auto`
(`sleep_clears_cache`) or refuses
`lmcache_unavailable:sleep_clears_cache` under `required`, even if the
combination is listed as certified. In particular, vLLM 0.32 and 0.33 retain
that guard. `restart_only` does not call sleep and is unaffected.
Preserving installations still need live qualification before `auto` can
use LMCache with parking; `required` can run them uncertified.
Keystone verifies the checkpoint before wake: preserved KV must never be
reused with changed weights. Engine-driven transfer reserves no held
engine KV.

**`keystone engine list`** shows an `LMCACHE` column: the registered version,
or `off (<reason>)` for a profile that cannot use it.

**Status.** `keystone status deployment <name>` shows a line per instance:

```text
LMCache   instance 0 on: pool 8.0 GiB (auto: one 32,768-token context of qwen3 at 144 KiB per token), used 1.3 GiB, overhead 800 MiB (measured), 212 hits / 260 lookups
LMCache   instance 1 on (uncertified: vLLM 0.32.0 / qwen3 / NVIDIA GB10 / deep is not in the qualified table): pool 12.0 GiB (auto: one 65,536-token context of qwen3 at 144 KiB per token), used 204.8 MiB, overhead 800 MiB (allowance)
warning: the LMCache pool (12 GiB) keeps about 55,900 tokens after eviction; one full context of 65,536 tokens needs 15 GiB: raise host_kv_limit or set lmcache_pool
LMCache   instance 2 off: LMCache needs vLLM 0.32.0 or newer
```

and `--json` an `lmcache` object (`state`, `reason`, `pool_bytes`,
`pool_source` (`auto`, `stated` or `default`), `pool_tokens`, `warning`,
`certified`, `used_bytes`, `overhead_bytes`, `measured`, `lookups`, `hits`; a
figure Keystone could not read is `null`, never zero). The event `lmcache_off`
records an instance and reason once per launch, `lmcache_pool_short` a pool
that keeps less than one context, and `lmcache_uncertified` a `required`
launch outside the certified table.

**Memory.** The memory Keystone sets aside for an instance covers the pool
plus the server's own memory in host RAM (on a GB10, the memory the GPU uses
too), and the pool counts against `host_kv_limit`. Until a deployment's
first measurement the server's own memory is charged at 1280 MiB plus 512 MiB
of GPU memory, the largest figures measured on a GB10 plus a quarter; after
it, at what was measured. The charge stays while the model is parked, and a
`restart_only` model's charge also holds the stopped engine's KV cache from
its park until a reading of the server's GPU memory after the wake shows it
released ([parking](parking.md#parking-with-lmcache)); a reading taken in that
window is never the measurement. The charge is never less than the server's
GPU memory as read: a larger reading raises it. `memory.request` stays the
engine's own GPU memory.

**Long prompts and the pool.** LMCache 0.5.6 starts evicting once its pool
is 80 % full and then drops a fifth of what it holds, so about 64 % of the
pool is sure to survive; Keystone renders those two settings
(`--eviction-trigger-watermark 0.8 --eviction-ratio 0.2`) so a later LMCache
cannot change them under it. With `lmcache_pool: auto`, the default, the pool
holds one full context of the deployment's model after an eviction: the
context (stated `context_length`, else the one Keystone fits) times the
model's KV bytes per token, divided by 0.64, rounded up to a whole GiB, and
never below 4 GiB. Measured on a GB10 with vLLM 0.32.0 and Qwen3-4B (144 KiB
of KV per token), a 12 GiB pool returned only 17,000 to 28,000 tokens of a
32,000-token prompt after other long prompts, and a 20 GiB pool all of them,
in 0.35 s instead of 7.85 s. Examples on a GB10 standalone, whose
`host_kv_limit` is 12.17 GiB:

| Model, context | Pool | Tokens kept after an eviction |
|---|---|---|
| Qwen3-4B, 8,192 | 4 GiB | about 18,600 |
| Qwen3-4B, 32,768 | 8 GiB | about 37,300 |
| Qwen3-4B, 65,536 | 12 GiB, warning | about 55,900 |
| Qwen3-32B, 32,768 | 12 GiB, warning | about 31,500 |

The pool counts against the machine's host-KV limit (a tenth of the memory
standalone observes at each start, 12.17 GiB on a 128 GB GB10, and
settable), so an automatic pool never exceeds that limit less the
deployment's own host KV. When it keeps less than one context, `deploy`,
status and the effective configuration warn ("the LMCache pool (12 GiB)
keeps about 55,900 tokens after eviction; one full context of 65,536 tokens
needs 15 GiB: raise host_kv_limit or set lmcache_pool"; `deploy` warns with
`--wait`) and the event
`lmcache_pool_short` records it once per launch; the model runs. When other
models already hold the host-KV room, an automatic pool shrinks to the room
left (whole GiB, at least 1 GiB) with the same warning, and with less than
1 GiB left the model runs without LMCache (`host_kv_room`). A host with no
`host_kv_limit` keeps automatic pools at 4 GiB. When Keystone cannot read the
model's KV size or context (an unreadable configuration, or an enrolled host
that has not sized the checkpoint yet), the pool is 4 GiB and status says
why. A stated `lmcache_pool` is used as given: a model whose stated pool
does not fit waits for room or is refused. To keep more:

```yaml
# The deployment
lmcache_pool: 20GiB
```

```bash
keystone start standalone --set host.resource_policy.memory.system.host_kv_limit=24GiB
```

On an enrolled host, raise `host_kv_limit` on the host memory domain in its
document ([settings](../operations/configuration.md#standalone-host-kv-limit)).

**Choosing.** A deployment's `lmcache` is `auto` (the default), `off` or
`required`. With `auto`, a deployment that cannot use LMCache runs without
it and says why. With `required` it refuses to start instead:
`lmcache_unavailable:<reason>` (`retention_zero:lmcache`,
`host_capability_missing:lmcache`), and a failure found at launch leaves
nothing running. `required` is never refused for being outside the
certified table or for running on several GPUs: it runs LMCache as an
uncertified setup, shown "LMCache on (uncertified: ...)" in status,
`certified: false` in JSON, a warning from `deploy --wait` and an
`lmcache_uncertified` event once per launch. A host's `lmcache: off` or
`retention: zero` keeps it off on that machine
([settings](../operations/configuration.md#lmcache-and-zero-retention)).

**When the engine does not start with it.** An engine that exits or does not
become ready with the connector is stopped with its server and started once
more without LMCache, with a warning and an `lmcache_off` event
(`engine_start_failed`); later starts of that revision with that engine go
straight to the start without LMCache. Under `required` the start fails
instead. A server that does not answer within 30 seconds of starting is
stopped and the engine starts without it (`server_start_failed`). A server
that exits while its engine serves fails the instance, which is started again
with a new, empty server (`lmcache_server_exited`).

**Local reach.** Any process on the machine can reach the server's loopback
ports, as it can reach a llama.cpp engine: read its configuration, list or
clear its cache, and store or look up KV under any salt. A parking model's
server also accepts engine-driven transfer. LMCache 0.5.6 unpickles inline
tensor payloads, so reaching that request port can execute code as the service
user. LMCache 0.5.7 and 0.5.8 instead validate a typed MessagePack tensor
envelope; this removes that particular inline-pickle path, not the local
caller's ability to read, replace or clear KV. No shared secret protects these
ports. On a machine with untrusted local users, set the host's
`lmcache: off` (or `retention: zero`), or the deployment's `lmcache: off`.

**Options.** Keystone renders the LMCache options itself: SGLang's
`--enable-lmcache` and `--lmcache-*` are refused in `extra_args`, so is a
vLLM `--kv-transfer-config` naming an LMCache connector, and `LMCACHE_*`
variables are reserved. A deployment that passes another KV connector runs
without LMCache (`kv_transfer_config_set`)
([engine options](engine-flags.md)).
LMCache 0.5.8's new Blend, P2P, shared Device-DAX, shadow-L1 and optional
storage-backend settings are not exposed. Its client configuration keeps the
same `mp_host`, `mp_port` and `extra_config` keys; no inherited `LMCACHE_*`
override is accepted. Usage reporting remains off in both the server and engine.
Normal shutdown should remove owned shared memory; forced-stop qualification
must also check the new LMCache-driven FD-channel socket under `/dev/shm`,
without touching another instance's resources.

## Engine tracing

With [tracing](../operations/configuration.md#tracing) on, Keystone's own
spans end at its forward to the engine. vLLM and SGLang can add their own
spans below it, sent to the same collector, when the host allows it:

```yaml
# host.yaml (standalone: host.observability.tracing.engines, with the
# endpoint in server.observability.tracing)
observability:
  tracing:
    endpoint: http://127.0.0.1:4318/v1/traces
    engines: on
```

`engines: on` needs the endpoint on loopback (`localhost`, `127.0.0.0/8` or
`::1`), usually an OpenTelemetry Collector on the same machine, which can
forward over TLS with its own credentials. The engines export without TLS, and
keeping their export on the machine keeps the promise that engines report
nothing off the host by Keystone's doing. Any other endpoint refuses the
host's start.

What Keystone renders on a launch with engine tracing:

| Engine | Options | Variables |
|---|---|---|
| vLLM 0.31.0 or newer | `--otlp-traces-endpoint <endpoint>` (never `--collect-detailed-traces`) | `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf`, `OTEL_SERVICE_NAME=vllm`, `OTEL_RESOURCE_ATTRIBUTES=keystone.deployment=<name>,keystone.instance=<index>` |
| SGLang 0.5.22 or newer | `--enable-trace --otlp-traces-endpoint <endpoint> --otlp-service-name sglang` | `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf`, `SGLANG_TRACE_LEVEL=1` |

The endpoint is passed exactly as the host states it. SGLang runs at trace
level 1 (important steps only), because its documentation warns that finer
levels cost throughput at large batch sizes; `SGLANG_TRACE_ASYNC` stays off,
so no exporter process joins the launch. The engine receives `traceparent`
(and the caller's `tracestate`) with each request, with Keystone's forward
span as parent, or the host ingress's span on another machine. No other
engine, and no launch without engine tracing, receives a trace header.

Each instance says what it runs with: `engine tracing: on`, or
`engine tracing: off (<reason>)` in `keystone status deployment <name>`
(`engine_tracing` with `state` and `reason` in JSON). The decision is made
when the instance launches and holds for that launch. The reasons, in the
order Keystone checks them:

- `host_off`: the host's `engines` is `off` (the default), or it names no
  endpoint.
- `engine_unsupported`: llama.cpp, TensorFold, a custom engine, vLLM before
  0.31.0 or SGLang before 0.5.22.
- `group`: the model runs across machines; groups run without engine tracing
  until a live check covers them. A model on several GPUs of one machine is
  one launch and can trace.
- `retention_zero`: the deployment or the machine sets `retention: zero`
  ([zero data retention](../operations/data-retention.md#zero-data-retention)).
- `not_installed`: the engine's environment lacks a package a traced engine
  imports: `opentelemetry-api`, `opentelemetry-sdk`, `opentelemetry-proto`,
  `opentelemetry-exporter-otlp-proto-common`, and the HTTP and gRPC OTLP
  exporters with their transports (`requests`, `grpcio`). Both engines import
  the two exporters together, so the gRPC one is needed even though Keystone
  uses HTTP. Keystone checks the installed files and runs nothing; the engine
  starts without tracing rather than failing. For SGLang the packages are its
  `tracing` extra.

**Owned options and names.** Keystone renders engine tracing itself, so the
engines' tracing options are refused in `extra_args` and in a profile's
arguments, in every spelling, whatever the host approves: vLLM
`--otlp-traces-endpoint` and `--collect-detailed-traces`; SGLang
`--enable-trace`, `--otlp-traces-endpoint`, `--otlp-service-name` and
`--trace-modules`. The variables `OTEL_*`, `SGLANG_TRACE_*`, `SGLANG_OTLP_*`,
`TRACEPARENT` and `TRACESTATE` (in any case) are refused in a profile or a
deployment (`engine_env_reserved:<name>`), on every engine. An installation
that approved `--otlp-traces-endpoint` before this release no longer admits
it: remove it from the deployment and set `observability.tracing.engines: on`
on the host instead ([engine options](engine-flags.md)).

**SGLang's machine ID.** SGLang's per-thread spans carry the machine's
`/etc/machine-id` in full as the attribute `host_id`, and its first 8
characters in the span name (`... (host:0123abcd | pid:4242)`). With the
endpoint on loopback, the ID reaches your own collector and goes wherever the
collector sends it. The machine-id manual asks that the ID not be exposed on
the network. To remove it before the collector forwards anything, use the
`attributes` and `transform` processors of the OpenTelemetry Collector
contrib distribution:

```yaml
processors:
  attributes/drop-host-id:
    actions:
      - key: host_id
        action: delete
  transform/drop-host-id:
    trace_statements:
      - context: span
        statements:
          - replace_pattern(name, "host:[0-9a-f]+ \\| ", "")

service:
  pipelines:
    traces:
      receivers: [otlp]
      processors: [attributes/drop-host-id, transform/drop-host-id]
      exporters: [otlphttp]
```

Neither engine's spans hold prompt
or output text; they carry token counts, sampling parameters, the served
model name, finish reasons and the engine's request ID
([Traces](../operations/data-retention.md#traces)).

## Tool calls and reasoning

vLLM and SGLang return structured `tool_calls` and a separate reasoning trace
only when they run with a tool-call parser and a reasoning parser. Keystone
picks both from the model's `config.json` and chat template for the families it
knows, with nothing in the deployment file:

| Model family | vLLM | SGLang |
|---|---|---|
| Qwen3.5, Qwen3.6, Qwen3.8 (`qwen3_5`, `qwen3_5_moe`) | `--tool-call-parser qwen3_coder --reasoning-parser qwen3 --enable-auto-tool-choice` | `--tool-call-parser qwen3_coder --reasoning-parser qwen3` |
| Qwen3 (`qwen3`, `qwen3_moe`) | `--tool-call-parser hermes --reasoning-parser qwen3 --enable-auto-tool-choice` | `--tool-call-parser qwen --reasoning-parser qwen3` |

A Qwen3 checkpoint whose template uses the XML tool-call format (Qwen3-Coder)
gets `qwen3_coder`, a template without tool calls gets no tool parser, and one
without `<think>` (an instruct-only model) gets no reasoning parser. Any other
model gets no parser, as before. `keystone status deployment` prints the choice
under the engine, here for FrogNano 4B (a Qwen3.5 checkpoint) on vLLM 0.30:

```text
Engine  vllm 0.30.0 (/home/me/venvs/vllm/bin/vllm)
Parsers tool calls: qwen3_coder, reasoning: qwen3 (model family qwen3_5)
```

To choose yourself, set either parser in the engine's block: `auto` (the
default), `none`, or the engine's parser name.

```yaml
engine_config:
  vllm:
    tool_call_parser: hermes
    reasoning_parser: none
```

The same option in `extra_args` still works and wins over `auto`, so recipes
that pass `--tool-call-parser` and `--reasoning-parser` by hand run unchanged;
those arguments are no longer needed for the families above. Naming a parser
in the block and passing the same option in `extra_args` is refused.
TensorFold handles tool calls itself and has no parser setting. llama.cpp
parses tool calls and reasoning from the model's chat template, with no setting.

[Engine options](engine-flags.md) lists, for each engine, which options are
typed fields, which pass in `extra_args`, which need host approval and which
Keystone reserves.

## Embedding models

A deployment with `api: embeddings` ([Embedding models](deploy.md#embedding-models))
starts its engine as an embedding server. What Keystone renders, and what it
refuses, on each engine:

| Engine | Rendered | Your options | Limits |
|---|---|---|---|
| vLLM | `--runner pooling`; vLLM picks the conversion itself, so a generative architecture becomes an embedding model | `--pooler-config`, `--hf-overrides` (for example `{"is_matryoshka": true}` for a model that can shorten its vectors) | `dimensions` only for a model vLLM knows can shorten its vectors; `base64` and `float` only (Keystone refuses vLLM's `bytes` forms) |
| SGLang | `--is-embedding` | `--json-model-override-args` | `dimensions` checked against the model's sizes |
| llama.cpp | `--embeddings`, and `--ubatch-size` and `--batch-size` equal to the context of one slot, so any input that fits the context fits one batch | one `--pooling <type>`, never `none`; your own `--ubatch-size` or `--batch-size` wins over Keystone's | `dimensions` ignored by llama.cpp, so Keystone refuses any but the model's own |
| TensorFold | nothing | | refused, `capability_missing:embeddings`: neither 0.6.6 nor 1.1.4 has an embeddings endpoint |
| custom engine | whatever the manifest says (`api: embeddings`) | | restarts instead of parking |

vLLM's `--runner` and `--convert` and SGLang's `--is-embedding` are reserved
on every deployment, chat ones included, so `extra_args` cannot turn a chat
deployment into an embedding server that would never pass its chat check. A
profile or deployment that passed them before this release is refused with
the usual reserved-option message. On llama.cpp `--embedding`, `--embeddings`
and `--rerank` stay reserved everywhere, and `--pooling` on chat deployments
([Engine options](engine-flags.md)). The larger batch sizes on llama.cpp cost
memory; state `resources` from the measured peak, as for
[decision models](deploy.md#decision-models).

vLLM and SGLang embedding deployments park `deep` with the same calls as chat
ones, and llama.cpp restarts. Parking an embedding server is checked by a
live row on each engine; if it fails on an engine, that engine's embedding
deployments restart instead.

### Live-row versions and models

The 0.2.0 embedding live rows (EM1 to EM9) run on vLLM 0.34.0, SGLang
0.5.23 and llama.cpp 1.1.0. They cover ten open-weight models at pinned
revisions on every engine that can run each. Rows have begun; no model has
passed all its rows yet. A model and engine pair will be named here once
its rows pass. The table below records source audited at vLLM 0.32.0,
SGLang 0.5.22 and llama.cpp 0.7.0 (b11669), not passed live results.

Keystone gives embeddings deployments no certified or uncertified status.
Nothing is refused or treated differently by engine version: every deployment
gets the same request checks, readiness embedding and wake or restart vector
check ([Checks and live rows](deploy.md#checks-and-live-rows)).

### llama.cpp and BERT-family text

On llama.cpp 1.1.0+1715275, BGE-base-en-v1.5 and all-MiniLM-L6-v2 produce
different vectors from the reference implementation for some Korean and
Hindi text: the engine's BERT tokenizer changes the text during normalization.
Tested English inputs agree. This is engine behavior, not a Keystone rewrite;
other BERT-family models need their own checks
([issue 351](https://github.com/shardiolabs/keystone/issues/351)).

### Model source support

| Model | Dimension | vLLM 0.32.0 | SGLang 0.5.22 | llama.cpp 0.7.0 |
|---|---|---|---|---|
| [Qwen3-Embedding-8B](https://huggingface.co/Qwen/Qwen3-Embedding-8B) | 4096 (shortens from 32) | registered, converted by vLLM | registered | registered, Qwen's Q8_0 GGUF |
| [Qwen3-Embedding-4B](https://huggingface.co/Qwen/Qwen3-Embedding-4B) | 2560 (shortens from 32) | registered, converted by vLLM | registered | registered, Qwen's Q8_0 GGUF |
| [bge-m3](https://huggingface.co/BAAI/bge-m3) | 1024 | registered | registered | registered, converted GGUF |
| [pplx-embed-v1-0.6b](https://huggingface.co/perplexity-ai/pplx-embed-v1-0.6b) | 1024 | not registered; remote code, to be tried live | not registered; remote code, to be tried live | not supported |
| [pplx-embed-v1-4b](https://huggingface.co/perplexity-ai/pplx-embed-v1-4b) | 2560 | not registered; remote code, to be tried live | not registered; remote code, to be tried live | not supported |
| [multilingual-e5-large](https://huggingface.co/intfloat/multilingual-e5-large) | 1024 | registered | registered | registered, converted GGUF |
| [bge-base-en-v1.5](https://huggingface.co/BAAI/bge-base-en-v1.5) | 768 | registered | registered | registered, converted GGUF |
| [all-MiniLM-L6-v2](https://huggingface.co/sentence-transformers/all-MiniLM-L6-v2) | 384 | registered | registered | registered, converted GGUF |
| [all-mpnet-base-v2](https://huggingface.co/sentence-transformers/all-mpnet-base-v2) | 768 | not registered; to be tried live | not registered; to be tried live | not supported |
| [Nemotron-3-Embed-1B-BF16](https://huggingface.co/nvidia/Nemotron-3-Embed-1B-BF16) | 2048 | not registered; to be tried live | not registered; to be tried live | not supported |

"Registered" means the engine's source lists the architecture; whether it
serves the model correctly is what the live rows establish. **Not
supported** marks a combination the engine cannot run: llama.cpp's converter
has no `PPLXQwen3Model` (pplx-embed), no MPNet (all-mpnet-base-v2) and only
the causal form of Nemotron 3 Embed's architecture. Keystone does not refuse
these; the engine fails to load the checkpoint and the start fails. The
pplx-embed checkpoints ship their own code, so on vLLM and SGLang they need a
profile added with `--allow-remote-code` and `engine_config.trust_remote_code: true`.

## vLLM weight loading while parking

A vLLM deployment that parks `deep` reloads its weights on every wake. Unless
you set a loader, Keystone uses `eager` on every machine.

`eager` reads each weight file into memory before loading. On a discrete GPU
(vLLM 0.29, Qwen3-4B) this cut a wake from 57 s to 7.5 s. On a GB10 (vLLM
0.30, Qwen3.8-27B NVFP4) each `eager` wake took 23-28 s and answered
correctly.

`lazy` maps the weight files instead of reading them up front. On a machine
with unified memory (GPU and system memory share one pool, like a GB10) it
holds far less memory: with Qwen3.6-35B NVFP4 on vLLM 0.30, around 34 GiB
while loading against `eager`'s 54 GiB, about 27 GiB against 44 GiB once
running, and around 8 GB still held after parking and waking three times in
a row against `eager`'s 28 GB. The cost is a slower start and wake (about
81 s against 51 s there). On vLLM 0.30 with Qwen3.8-27B NVFP4, a `lazy` wake
took over two minutes to reload the weights and did not complete, so check
that your model wakes within its wake window (`timeouts.wake`) before relying
on it. Choose it in the deployment:

```yaml
engine_config:
  vllm:
    safetensors_load_strategy: lazy   # eager (the default while parking) or lazy
```

A deployment that does not park renders the loader only when you set it.
Passing `--safetensors-load-strategy` in `extra_args` is refused; use the
field.

## First model on each engine

One example per engine, from adding it to a first answer, on one GB10 machine
running `keystone start standalone` ([Run on one machine](one-machine.md)).
The deployment files are in [`docs/examples/`](../examples/). Each run below
started after the previous engine's deployment was deleted and its profile
removed, which is why the engines file revision grows. All three use the
same request; the API key comes from the credentials file the start banner
names:

```bash
KEY=$(sed -n 's/^api_key: //p' ~/.local/state/keystone/identity/credentials)
```

### vLLM 0.31: Qwen3-4B

<!-- include: ../examples/deployment-vllm.yaml -->

```bash
keystone engine add ~/venvs/vllm
```

```text
Registered vllm (vllm 0.31.0)

  Executable     /home/me/venvs/vllm/bin/vllm
  Deep park      enabled
  CUDA           /usr/local/cuda
  Engines file   /home/me/.config/keystone/engines.yaml (revision 1)
  Published      yes
```

```bash
keystone deploy model --file docs/examples/deployment-vllm.yaml
```

```text
Request identity: 01M511394XJDYWP78SNPBMDWPF (reuse --request-id 01M511394XJDYWP78SNPBMDWPF to recover this command)
Deployment qwen3-4b-vllm created (revision 1)

  Deployment ID       01M511395WX25N9ZWT1BQAGMX0
  Operation           01M511395WXENKZ1KDWHMYT5Q9
  Checkpoint digest   being measured
the checkpoint digest of qwen3-4b-vllm is being measured; `keystone start deployment qwen3-4b-vllm --wait` waits for it and starts the deployment
```

```bash
keystone start deployment qwen3-4b-vllm --wait
```

```text
Request identity: 01M5113969KYJNVCZ4JQQEQB32 (reuse --request-id 01M5113969KYJNVCZ4JQQEQB32 to recover this command)
Waiting for the model source of qwen3-4b-vllm to be downloaded and verified (at most 900s)
Started qwen3-4b-vllm: ready

  Ready       1/1
  Hosts       host-b
  Operation   initialize succeeded
```

It was ready 53 seconds later, the checkpoint already downloaded. `/no_think`
turns off Qwen3's thinking for one message:

```bash
curl -s http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "qwen3-4b-vllm", "messages": [{"role": "user", "content": "Name the largest planet in one sentence. /no_think"}]}' \
  | jq -r '.choices[0].message.content'
```

```text

The largest planet in our solar system is Jupiter.
```

Keystone picks Qwen3's reasoning parser ([Tool calls and
reasoning](#tool-calls-and-reasoning)), so the empty thinking block goes to
the message's `reasoning` field (`reasoning_content` on SGLang) and only the
two line breaks after it stay in `content`.

### SGLang 0.5.21: Qwen3-4B

<!-- include: ../examples/deployment-sglang.yaml -->

```bash
keystone engine add ~/venvs/sglang
```

```text
Registered sglang (sglang 0.5.21)

  Executable     /home/me/venvs/sglang/bin/python3
  Deep park      enabled
  CUDA           /usr/local/cuda
  Engines file   /home/me/.config/keystone/engines.yaml (revision 3)
  Published      yes
```

```bash
keystone deploy model --file docs/examples/deployment-sglang.yaml
```

```text
Request identity: 01M51156B1F2ZDE4GD8ZHYZXTV (reuse --request-id 01M51156B1F2ZDE4GD8ZHYZXTV to recover this command)
Deployment qwen3-4b-sglang created (revision 1)

  Deployment ID       01M51156BX5HSE082HWSF304MG
  Operation           01M51156BX8TZ8KK2ZCYAQ181Y
  Checkpoint digest   being measured
the checkpoint digest of qwen3-4b-sglang is being measured; `keystone start deployment qwen3-4b-sglang --wait` waits for it and starts the deployment
```

```bash
keystone start deployment qwen3-4b-sglang --wait
```

```text
Request identity: 01M51156C7C3FPGR5E0QEP063P (reuse --request-id 01M51156C7C3FPGR5E0QEP063P to recover this command)
Waiting for the checkpoint digest of qwen3-4b-sglang to be measured (at most 900s)
Started qwen3-4b-sglang: ready

  Ready       1/1
  Hosts       host-b
  Operation   initialize succeeded
```

Ready after 91 seconds.

```bash
curl -s http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "qwen3-4b-sglang", "messages": [{"role": "user", "content": "Name the largest planet in one sentence. /no_think"}]}' \
  | jq -r '.choices[0].message.content'
```

```text

The largest planet in our solar system is Jupiter.
```

### TensorFold 0.6.6: Nemotron 3.5 Lightning 30B-A3B 4-bit

<!-- include: ../examples/deployment-tensorfold.yaml -->

```bash
keystone engine add ~/venvs/tensorfold
```

```text
Registered tensorfold (tensorfold 0.6.6)

  Executable     /home/me/venvs/tensorfold/bin/tensorfold
  Deep park      disabled
  CUDA           /usr/local/cuda
  Engines file   /home/me/.config/keystone/engines.yaml (revision 5)
  Published      yes
```

```bash
keystone deploy model --file docs/examples/deployment-tensorfold.yaml
```

```text
Request identity: 01M5118700HSCYNZM3D0P5FF1B (reuse --request-id 01M5118700HSCYNZM3D0P5FF1B to recover this command)
Deployment nemotron-30b created (revision 1)

  Deployment ID       01M511870J843YX6WWPYTRG6BM
  Operation           01M511870JHJ94JDGQQVH4QMDP
  Checkpoint digest   being measured
the checkpoint digest of nemotron-30b is being measured; `keystone start deployment nemotron-30b --wait` waits for it and starts the deployment
```

```bash
keystone start deployment nemotron-30b --wait
```

```text
Request identity: 01M511870W3RP14F3CVZXSSHXM (reuse --request-id 01M511870W3RP14F3CVZXSSHXM to recover this command)
Waiting for the model source of nemotron-30b to be downloaded and verified (at most 1800s)
Started nemotron-30b: ready

  Ready       1/1
  Hosts       host-b
  Operation   initialize succeeded
```

The 18.5 GB checkpoint was already downloaded; this first start was ready
after 109 seconds, and a later `start` after `stop` in 12 seconds. A first
download adds its own time (17.5 minutes on an earlier run). Nemotron thinks
before it answers and returns the thinking in `reasoning_content`:

```bash
curl -s http://127.0.0.1:8443/v1/chat/completions \
  -H "Authorization: Bearer $KEY" -H 'Content-Type: application/json' \
  -d '{"model": "nemotron-30b", "messages": [{"role": "user", "content": "Name the largest planet in one sentence."}]}' \
  | jq -r '.choices[0].message.content'
```

```text
Jupiter is the largest planet in our solar system.
```

### TensorFold native 1.0.0 and 1.1.5: Nemotron 3.5 Lightning 30B-A3B 4-bit

The same checkpoint on TensorFold's native line
([TensorFold native](#tensorfold-native-1x)), registered beside the 0.6.6
profile, which keeps the name `tensorfold`:

<!-- include: ../examples/deployment-tensorfold-native.yaml -->

```bash
keystone engine add ~/tensorfold-1.0.0 --name tensorfold-1-0-0
keystone deploy model --file docs/examples/deployment-tensorfold-native.yaml
keystone start deployment nemotron-30b-native --wait
```

For 1.1.5, register `~/tensorfold-1.1.5 --name tensorfold-1-1-5` and name
that profile in `engine:`. This release has not run either version on a
GB10 yet: the live rows that certify them (TF1 to TF14) are still to run,
so both start as uncertified setups and 0.6.6 above stays the documented
way to run this model until they pass. The commands and the request are the
same as for 0.6.6.

To clean up after each one, `keystone delete deployment <name> --stop`, then
`keystone engine remove <profile>` once the stop has finished. Neither touches
the downloaded weights.

## Engine variables

`--env` gives the engine a variable on every launch with the profile.
`--approve-env` names the variables a deployment may set in
`engine_config.env` (a name, or a name ending in `*`):

```bash
keystone engine add ~/venvs/sglang --env SGLANG_ENABLE_JIT_DEEPGEMM=0 --approve-env 'MBX_*'
```

Both are repeatable. Keystone refuses names it sets itself
(`engine_env_reserved:<name>`), and a deployment name the profile does not
approve (`engine_env_not_approved:<name>`). For a model across machines,
register the same variables and approvals on every machine. Variables, the
names Keystone owns and how status shows them:
[Engine environment](../operations/configuration.md#engine-environment).

## Groups across machines

A model can run as a group, one rank per machine
([One model across machines](several-machines.md#one-model-across-machines)).
What each engine runs:

| | vLLM 0.30.0 | SGLang 0.5.21 | TensorFold 0.6.5 |
|---|---|---|---|
| Tensor parallel across machines | yes | yes | `tensor_parallel: 2` only |
| Pipeline parallel across machines | yes | yes | no |
| Machines | any number that divides tensor × pipeline parallel | any number that divides tensor × pipeline parallel | exactly 2 |
| Parking | deep, every rank | deep, every rank | restart only |

Any shape in the table is accepted, with no warning. Live qualification covers
two machines only, with the versions in the table header; other versions this
release knows are expected to behave the same but were not run as groups.

SGLang groups park and wake again. In 0.1.3 they restarted instead: in a live
run (SGLang 0.5.21, tensor parallel 2 across two GB10 machines) a group's
first wake reloaded the head's weights, then failed `restore_uncertain` and
stopped the group. Keystone had read each machine's memory report before
checking the woken model, and by the time those checks finished the reports
were too old to record. A wake now records reports read after its checks.
With no `residency`, an SGLang group gets `deep`.

## List and remove

```bash
keystone engine list
```

```text
PROFILE        SOURCE                ENGINE   VERSION     CUSTOM   DEEP PARK   IDLE SIGNAL   ENGINE KEY   PUBLISHED   DEPLOYMENTS
basal-serve    custom-engines.yaml   custom   2.2.0       yes      disabled    none          none         published   -
vllm           engines.yaml          vllm     0.31.0      no       enabled     -             -            published   -
vllm-nightly   engines.yaml          vllm     0.32.0rc1   yes      enabled     -             -            published   -
```

`IDLE SIGNAL` and `ENGINE KEY` apply to custom engines only (`-` for the
others): the idle signal the manifest states, or `none`, and whether Keystone
gives the engine a key per launch (`per-launch`) or it listens without one
(`none`).

`PUBLISHED` shows whether the running Keystone uses it (`unknown` while Keystone is
not running). `keystone list engines` lists the engines of every host on a server, and of this machine on a standalone.

```bash
keystone engine remove vllm-nightly
```

```text
Removed vllm-nightly

  Engines file   /home/me/.config/keystone/engines.yaml (revision 3)
  Published      yes
```

Removal is direct and needs no confirmation, with or without a terminal.
It accepts `--yes` as a no-op for scripts. Custom-engine registration still
requires confirmation before running a custom program (or `--yes`); ordinary engine add needs no
custom-program consent.

Add `--json` for the JSON result, for example `"published":"published"` in
the record of `engine add` and `engine remove`.

A profile a deployment still uses is not removed; the command names the
deployment. `--drain` stops those deployments first. Removing needs Keystone
running.

The last engine can be removed too. Keystone keeps running with none, keeps its
deployments and places none until you add one. Its start banner and
`keystone status deployment` then say to run `keystone engine add <path>`. A new deploy that names a
profile nobody publishes is refused at once.

`keystone status deployment` shows the engine a deployment actually runs: its
profile, version and executable, as the deployment was set up with them. If you
register the profile again at a new version, an existing deployment keeps the
old engine, and the status adds a note to redeploy to use the new one.

A model can be named by its Hugging Face cache directory
(`snapshots/<rev>`) as it is.

### TensorRT-LLM profiles in 0.3.0

0.3.0 removes TensorRT-LLM as a built-in engine. A store that holds saved
TensorRT-LLM deployments still opens, on standalone and on a server, and the
other deployments run. The saved deployments stay readable and removable.

Starting, switching to or activating one is refused with
`engine_unavailable_in_release:tensorrt_llm`, exit 5. The message names the
profile. To clear it:

- For a registered profile, run `keystone engine remove <name>`.
- For a profile declared in the host document, delete it from
  `runtime_profiles` there.
- If the deployment was saved before profile names were recorded,
  `keystone engine list` shows the registered profiles.

Then choose a supported profile for the deployment before starting it again.
No launch path for TensorRT-LLM remains in this release.

## System services

For managed installations, registration must use the installation role's user.
Do not switch to an administrator's identity with bare `sudo`. The user, home,
data home, state directory and configuration must match the service's actual
environment, especially a custom data home:

```bash
sudo -u ROLE_USER -H env HOME=/home/me XDG_DATA_HOME=/home/me/.local/share KEYSTONE_STATE_DIR=ROLE_STATE /home/me/.local/bin/keystone --config ROLE_CONFIG engine add INSTALL_PATH --name ENGINE_NAME
```

Replace the placeholders with the service's actual values and use the exact
installation path from its handoff. Use the Keystone executable in the service's
`ExecStart`; the example uses a user-local binary rather than relying on sudo's
search path. The administrator's home and state do not identify the service's
installation. The same identity/environment rule applies to its other engine
commands.

Next: [Deploy a model](deploy.md).
