# Runtime preflight

## Installation identity and capability probes

ADR 0008 (owner decision 2026-09-23) retired the pinned SGLang source audit
(`sglang_source_preflight.py`) and the pinned saver source inventory
(`saver_source_preflight.py`). No file of an engine installation is compared to
hard-coded hashes, and no permission rule applies to installation files, so a
custom, patched or group-writable build is not refused for being one.

Instead the host agent records each installation's fingerprint at registration
(the engine package's version and a `sha256:` digest over its files; see
`crates/keystone-agent/src/installation.rs`) and flags drift when a later launch
measures something else. Drift refuses a launch only under the installation's
host policy `security.installation_drift: refuse`; the default is `warn`.

`engine_capabilities.py` probes, by shape, the internals keystone hooks: the module
imports, the attribute or method is callable, the record declares the field,
the router serves the route, the metrics module names the gauge. Capabilities
are `core`, `deep_park`, `metrics` and (SGLang) `observation`. A missing one
refuses only the dependent feature with the closed category
`capability_missing:<name>`:

- `sglang_entry.py` probes after its guarded import: `core` for every launch,
  `deep_park` (saver adapter, importable saver, release, resume, reload-from-disk
  and flush routes) only when the memory saver is on, which is what `deep`
  residency renders. A `restart_only` launch serves on a build without the
  saver hooks.
- `vllm_entry.py` probes `deep_park` (sleep and middleware destinations, sleep,
  wake, collective RPC and prefix-cache routes) only when sleep mode is on.
- The host agent runs `python -I -S engine_capabilities.py <engine>
  <site-packages>` under the installation's own interpreter, bounded in time
  and output, before admitting a launch whose tier depends on a gated feature,
  and before a Park. The command prints one JSON report of missing probe
  labels per capability; it never prints paths or exception text.

Probes that pass are not evidence that a build serves a model or parks
correctly.

Before a memory-saver SGLang launch spawns children, the protected entry replaces
`LD_LIBRARY_PATH` with CUDA runtime library directories recorded by the selected
installation's `nvidia-cuda-runtime` wheels (including CUDA-suffixed distribution
names). Canonical library paths must stay inside that installation; paths with
loader separators or expansion tokens are excluded. No ambient loader path,
guessed toolkit directory, package import or `.pth` hook is used. Without a
wheel runtime, the variable is removed and the loader's normal system search
remains. This is needed because the saver's `LD_PRELOAD` is resolved before a
spawned Python interpreter can import torch and find its wheel-shipped CUDA
dependencies. CPU ELF regression coverage exercises that pre-Python dependency
load for two children; it is not GPU qualification or proof of parking.

## Shipped inside the binary

Every `runtime/*.py` here (never `runtime/tests`) is compiled into the `keystone`
binary with a manifest of SHA-256 digests (`crates/keystone-agent/build.rs`;
SPEC §3.3, ADR 0001, owner decision 2026-09-24). A host without a declared
`runtime_dir`, and standalone without `KEYSTONE_RUNTIME_DIR`, write them to the
managed `<state_dir>/runtime` at `init` and every start, refreshing it after an
upgrade and restoring it if it was changed; a directory without keystone's marker
is refused, never overwritten (`crates/keystone-agent/src/embedded_runtime.rs`).
A new module added here ships with the next build; an untracked one makes
`packaging/release.sh` refuse the tree as dirty.

## Owner-only rule for keystone's own helpers

`owner_only.py` mirrors `crates/keystone-adapters/src/owner_only.rs`: a file or
directory keystone put there itself is trusted when owned by root or the service
user, never writable by other, and group-writable only through the owning
user's private group. It governs this directory's modules, the protected entry
path, the reviewed saver library the scheduler binding reads, and the
observation listener's ancestor directories. keystone's private state stays strict:
the listener's own 0700 directory and 0600 socket admit no group write.

## Native startup output and external plugins

`sglang_device.collect_inventory()` reads a bounded local NVIDIA PCI/UUID
inventory from fixed Linux proc/sysfs roots without importing native libraries.
`observe_placement(spec, trusted_mapping)` recollects it twice and requires an
explicit service-authorized UUID/inventory digest plus that exact full UUID in
the inherited `CUDA_VISIBLE_DEVICES`. It never sets the environment or infers a
CUDA index from a logical device name. The inventory digest includes boot identity
and is separate from the policy's opaque hardware fingerprint. Trusted kernel
mounts and service-side mapping/namespace provisioning remain required.

`sglang_startup_guards` supplies narrow preimport helpers for a fresh, isolated
service-owned child only. SPEC §13.3 (amended 2026-10-08): the engine's output
is kept at SGLang's default level (info) with request logging off. The
launcher pipes stdout and stderr into keystone's redacting log writer
(`crates/keystone-launchers/src/engine_log_relay.rs`), which replaces the
launch's keys by value and credential shapes by rule before anything reaches
the private log, native writes and descendants included.
`install_log_scrubber()` additionally scrubs Python-level log records and
stream writes. Report only fixed exit/status categories externally.

For development, the operator may explicitly run
`keystone start standalone --debug-engine-logs`. This enables native debug verbosity
and writes full output to the launcher's private engine log files without the
writer. Those files may contain credentials or other sensitive data; they are
marked raw and never copied into management responses, errors or journals. The
flag is process-local and is not persisted. Plugin, capability, checkpoint, and
placement checks remain enforced in either mode.

`enforce_closed_plugins()` rejects already imported `sglang`, `torch`,
`transformers`, or `torch_memory_saver` roots and submodules, any
`SGLANG_PLATFORM`, any `SGLANG_PLUGINS` other than Keystone's
`keystone-loads-no-plugins` selection, any `SMG_*` variable, installed platform
entry points, and installed general plugins, without loading their targets.
Under exactly that selection, which names no entry point so SGLang's loader
skips every plugin, it accepts general plugins from the distributions SGLang
itself requires (`smg-grpc-servicer`, a dependency of SGLang 0.5.22) and no
others. Run it before imports in
every spawned Python interpreter under trusted immutable package/metadata/search
paths. The no-site isolated launch disables automatic `site` initialization;
production composition still needs explicit verified package roots, without
executing `.pth` hooks or calling `site.main()`. `trusted_search_path()` gives
the entry's composition: the launcher-selected site-packages, then
`nvidia_cutlass_dsl/dsl_packages` inside it when both components are real
directories (SGLang 0.5.22 imports `cutlass` from there; the vendor `.pth` hook
that would add it never runs). Spawned children receive this `sys.path` from
CPython spawn. An empty `SGLANG_PLUGINS` selector
is not an upstream disable switch. An empty no-site metadata search is not proof
that the eventual native package environment contains no plugins.

These helpers do not block explicitly opened file/network/terminal logs, attest
all imported code, or authorize native startup by their presence alone. Effective recipe checks, physical placement, worker enrollment,
and actual saver/allocation evidence remain independent obligations.

## Scheduler allocation observation transport

The observation path composes an enrolled scheduler's existing saver instance,
`sglang_scheduler_observer` safe-point bridge, `sglang_observation_transport`
framing/authentication, and `sglang_observation_server` protected Unix listener.
No helper imports an engine or converts allocation facts into Ready, idle,
release, residency, or qualification evidence; the host fuses them with its own.

On a launch across several GPUs, enrollment reads the scheduler's `tp_rank`
when present. SGLang 0.5.22 instead keeps it in the initialized process-local
`sglang.srt.runtime_context.get_parallel()` context. That already-loaded
context supplies the rank when the scheduler has no such field. Missing,
non-integer or out-of-plan ranks refuse enrollment; none defaults to rank zero.

`SchedulerObservationServer.start(...)` requires the exact current scheduler
identity and a separately enrolled live controller identity. It creates a new
socket only, under a canonical service-owned 0700 directory whose ancestors
follow the owner-only rule. Existing files/sockets are never adopted, replaced or repaired. The
socket is 0600, descriptors are non-inheritable, and one worker handles accepted
connections through one retained transport instance. The existing bounded replay
set therefore spans connections rather than resetting on each accept. The socket
is bound, and the host connects, through a descriptor of its directory
(`/proc/self/fd/<fd>/<leaf>`), so a directory path of any length fits the
108-byte `sun_path`.

Retain the server for the scheduler lifetime. `close()` interrupts socket I/O and
waits at most three seconds for the worker. If a bridge or kernel call remains
stalled, close reports a generic error and retains custody until a later close
can confirm the thread ended. Successful close removes only the unchanged owned
socket; a replaced path is never unlinked. This is transport shutdown, not engine
cleanup or proof of memory release. Root/service UID and descriptor custody remain
trusted assumptions; the listener is not a sandbox against either.

Production enrollment (SPEC §9.2). A memory-saver launch whose host supplies a
private observation directory (`KEYSTONE_OBSERVATION_DIR`, 0700) is started with
`sglang_observation_enrollment.run_enrolled_scheduler` as SGLang's scheduler
process target. In the scheduler process, after the Scheduler is built and
before its event loop, it installs the bridge with the SGLang 0.5.20 and
torch-memory-saver 0.0.10 reader (`sglang_saver_residency`), starts the listener
at `<dir>/<binding>.sock` in key mode, and writes `<dir>/<binding>.json` (0600):
binding, incarnation, the scheduler's process identity and the preload
library's path and digest. torch-memory-saver 0.0.10 exports no allocation
snapshot, so the reader takes the saver's per-tag MemPool segments and asks the
CUDA driver (`cuMemRetainAllocationHandle`, libcuda only if already loaded)
whether physical memory backs each one: a pause unmaps it, a resume maps it
again. Key mode replaces the enrolled controller PID with a per-launch key
derived from the admin credential, so a restarted host still observes the
launch it owns. Any enrollment failure leaves the engine serving without an
observation, names its stage on the engine's log
(`keystone_saver_enrollment_refused`), and the host refuses Park unchanged; an
embedded park refusal then says the observation is not enrolled. The host side is
`crates/keystone-agent/src/native_execution/saver_source.rs`.

The Rust `NativeObservationClient` interoperability fixture now uses this actual
listener and transport with synthetic saver facts in an isolated CPU Python
process, in both the enrolled-peer and key modes. Those fixtures use synthetic allocation observations; they do not load
a GPU or native engine. Current verification counts and installation limitations
are tracked in [F2 continuation status](../docs/runbooks/f2-current-status.md).

## Checkpoint identity

ADR 0014 §7 (WE3) retired the pinned checkpoint preflight
(`checkpoint_manifest.py`, `checkpoint_preflight.py`). Checkpoint identity is
now a `sha256:` digest over a canonical manifest of every file in the
checkpoint (relative path, size and SHA-256), measured in Rust by the host that
holds it (`crates/keystone-agent/src/checkpoint.rs`), recorded by the server when
the deployment is accepted, and re-verified by the host before every launch and
wake, for both engines. Nothing in this directory checks checkpoint files.

The descriptor-safe open chain the preflight introduced lives on in
`pinned_file_observation.py`, used only by the saver library binding
(`sglang_saver_binding.py`). Its failures expose the closed codes
`invalid_root`, `unsupported_platform`, `unsafe_file`, `artifact_missing`,
`artifact_changed`, `artifact_mismatch` and `io_error`.
