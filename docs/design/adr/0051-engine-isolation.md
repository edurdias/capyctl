# ADR 0051 — Required, opt-in filesystem and network confinement for engines

**Status:** Proposed (2026-12-03; for owner approval).
**Release:** Next minor release; not a 0.2.x patch.
**Amends, if accepted:** SPEC §§9.1, 13, 14, 17, 18 and 20; ADR 0012's local control transport, ADR 0014's effective launch configuration and ADR 0017's capability catalogue.
**Related:** ADR 0027 (owned helpers), ADR 0028 (groups), ADR 0031 (custom engines), ADRs 0033–0034 (LMCache), ADR 0037 (tracing); installation ADR 0044 and build-phase ADR 0049 on their proposal branches.
**Issues:** [366](https://github.com/edurdias/capyctl/issues/366), [371](https://github.com/edurdias/capyctl/issues/371).

## Context

The owner decided on 2026-12-03 to ship filesystem and network confinement
**together in the next minor release**, opt-in and off by default. A requested
protection is mandatory: if the machine cannot enforce it, the engine does not
start, and the refusal names the reason. There is no silent fallback. Separate
host users and full namespace/container isolation come later. This proposal
settles the mechanisms and operator contract; it implements nothing.

Today, CapyCTL clears the child environment, supplies selected values, disables
usage telemetry by default, records process identities and owns process groups.
These prevent accidental inheritance and unsafe stops, not hostile engine access
to the role user's files or network. Packaged service restrictions surround the
role and all its engines together. A read-only home still permits reading it.
Binding HTTP to loopback does not restrict outbound connections.

The production launcher starts a process-group leader behind an acknowledgement
gate, durably associates its identity, then executes the adapter's command.
vLLM's interpreter already runs a checked entry; SGLang's interpreter runs a
checked entry with sealed launch/credential descriptors. TensorFold, llama.cpp
and custom manifests have other executable paths. A Python entry alone cannot
confine native engines, Python startup hooks or custom executables. Sources:
[`durable.rs`](../../../crates/capyctl-launchers/src/durable.rs),
[`owned_launch.rs`](../../../crates/capyctl-launchers/src/owned_launch.rs),
[`exec.rs`](../../../crates/capyctl-launchers/src/exec.rs), and the
[vLLM](../../../crates/capyctl-adapters/src/vllm/args.rs),
[SGLang](../../../crates/capyctl-adapters/src/sglang/args.rs),
[TensorFold](../../../crates/capyctl-adapters/src/tensorfold/args.rs),
[llama.cpp](../../../crates/capyctl-adapters/src/llamacpp/args.rs) and
[custom](../../../crates/capyctl-adapters/src/custom/args.rs) renderers.

I assume hostile engine code, imported model code, native dependencies or a
compromised parser. I do not assume a hostile administrator, compromised kernel
or NVIDIA driver can be contained here. Isolation does not separate requests
inside one engine, prevent malicious responses, provide a GPU-memory quota or
prevent every denial of service. The engine necessarily sees the requests and
its own serving/control credentials. It must not gain the role's credentials or
another deployment's model/cache contents.

Unprivileged user namespaces are unavailable on some target distributions. The
owner observed `bwrap` fail with `setting up uid map: Permission denied` and
`unshare --user` fail with `Operation not permitted` on two GB10-class machines.
Those observations stand; they are not retested here. A kernel-version string,
installed `bwrap` or permissive sysctl is not proof of a usable namespace.

## Decision

### 1. Configuration names, minimum policy and launch identity

I propose one cumulative setting, `engine_isolation`, with these values:

| Value | Required protection |
|---|---|
| `off` | Today's launch contract; no new isolation claim. |
| `files` | Landlock filesystem-content confinement and private writable areas. Network remains allowed. |
| `files+network` | `files` plus only the role's declared HTTP/control/observation channels and internal communication within this engine's service group; no outside IP or unrelated host-service access. |

The role default is `host.engine_isolation: off`; standalone uses the same
embedded-host field. A deployment's top-level `engine_isolation` overrides the
default. Administrator-owned `host.minimum_engine_isolation: off` is a security
floor, not another default. Resolution takes the stronger of the chosen setting
and that floor, records both inputs, and reports any elevation. A deployment
cannot lower the floor. Unknown values are errors. Later identity/full profiles
need a versioned extension; no future value is accepted as a no-op today.

Illustrative future configuration, not accepted syntax in 0.2.0:

```yaml
host:
  engine_isolation: off
  minimum_engine_isolation: files
# In a deployment document:
# engine_isolation: files+network
```

The host enforces its floor independently of the server. Server preflight and
placement evaluate it too. A new floor blocks weaker **new** launches immediately;
existing weaker engines are visibly noncompliant until an explicit restart/stop.
It never freezes or kills them implicitly. That transition must be shown before
an administrator saves the floor; status must not claim the floor is already
satisfied by surviving engines.

Effective configuration includes the deployment/default choice, its provenance,
host minimum, resolved requirement, immutable filesystem/IPC policy digest,
installation/model fingerprints, offline policy and selected backend. A policy
change applies at the next launch, including a restart-only wake. A live deep
wake retains its original sandbox. An existing process is never relabelled after
a configuration edit, role restart or kernel upgrade. Status shows desired versus
launch-effective protection and `restart_required`; an old launch without an
isolation receipt is `not_recorded`, never inferred protected.

### 2. One trusted shim below every adapter

I propose a small, single-threaded native CapyCTL launcher shim, installed and
fingerprinted with CapyCTL, at the common process-launch boundary in
`crates/capyctl-launchers`. Composition becomes:

```text
role -> durable ownership gate -> isolation shim -> exec(adapter argv)
                                             -> checked Python entry, if any
                                             -> engine and inherited descendants
```

The gate associates the shim's host PID, boot ID, start ticks and process group
before release. The shim executes the engine in place: **same PID and process
group**, not a background shell, daemon or wrapper PID reported as the engine.
Both durable and direct exec launchers must use it for every non-off launch,
including custom engines, restart-only wakes and every permitted helper. The
existing vLLM/SGLang entries and their validation remain inside the boundary.

The shim receives a bounded, sealed policy descriptor, not shell fragments or
secret arguments. It validates the policy, fingerprints and resolved path
identities; closes the launch gate and all unrelated descriptors; replaces stdin
with null; retains only approved sealed credentials, append-only log pipes,
setup acknowledgement and explicitly declared observation/IPC channels. It closes
policy/setup descriptors before engine execution, with the setup pipe
close-on-exec so exec failure is distinguishable from successful handoff. No
inherited network socket, io_uring ring, role file, directory descriptor or
manager/broker connection reaches engine code. Descriptor transfer from an
outside peer is not an undeclared way to acquire authority.

It sets private cwd, HOME, XDG/config/cache/tmp values **before imports**, sets
`PR_SET_NO_NEW_PRIVS`, clears capabilities, applies all required Landlock rights
and the selected network restrictions, and then execs the exact argument vector.
Descendants inherit the policy. Setup errors exit before any engine code; the
role keeps ownership/accounting until verified cleanup. The sealed launch record
binds enforcement receipt, backend, endpoint, identities and policy digest;
health alone is not evidence of confinement.

### 3. Files: rights, paths and private caches

[Kernel documentation](https://docs.kernel.org/userspace-api/landlock.html) and the
[ABI release table](https://man7.org/linux/man-pages/man7/landlock.7.html) establish
these mainline minima. The syscall's reported ABI, not `uname`, controls admission:

| Feature | First ABI / mainline kernel | Use here |
|---|---|---|
| Filesystem read/write/execute, creation and removal | 1 / 5.13 | Basis, but insufficient alone for `files`. |
| Cross-directory link/rename (`REFER`) | 2 / 5.19 | Handled explicitly. |
| Truncation (`TRUNCATE`) | 3 / 6.2 | **Minimum for `files`**, so read-only content cannot be truncated. |
| TCP bind/connect port rules | 4 / 6.7 | Port restriction only, never an address guarantee. |
| Device ioctl control | 5 / 6.10 | Report actual handling; CUDA requires allowed driver ioctls. |
| Abstract Unix-socket and signal scoping | 6 / 6.12 | Required for the non-namespace network backend; used and reported for `files` when available and compatible. |
| Pathname Unix-socket resolution | 9 / 7.1 | Enables the namespace-free IPC boundary below; not assumed on 6.17 kernels. |

Landlock needs neither privilege nor a namespace, but it must be built and
enabled. All content rights, including writes, creation, removal, `REFER` and
`TRUNCATE`, are handled deny-by-default; only declared paths receive rights.
No best-effort dropping of a required right is permitted. Later optional rights
are separately reported and never silently added to the named promise.

The allowlist is assembled from resolved, qualified manifests, not `/home`, the
whole model store, the role state root, all of `/dev` or all of `/proc`:

| Access | Paths and family-specific requirements |
|---|---|
| Read/execute | Exact engine installation and executable, interpreter/stdlib/site-packages for vLLM, SGLang, Python TensorFold and Python custom programs; separately exposed checked CapyCTL runtime entries/guards. Native TensorFold and llama.cpp get their binary and dependency closure, not an unrelated Python environment. A custom manifest declares its executable, code/interpreter and required extra paths with access class. |
| Read/execute as needed | Loader, loader configuration/cache and resolved system libraries; matching `libcuda.so.1`, NVML `libnvidia-ml.so.1` when used, PTX/JIT driver libraries such as `libnvidia-ptxjitcompiler.so` and `libnvidia-nvvm.so`; installed CUDA runtime, cuBLAS/cuBLASLt, cuDNN, NCCL and framework libraries. Qualified offline JIT recipes also need nvcc/ptxas/nvlink, compiler resources and headers. Never CUDA stub libraries. |
| Read-only model content | This deployment's complete pinned source, tokenizer, templates/processors, approved custom model code, drafter, projector and adapters. No other deployment's private source tree. A shared immutable blob is permitted only when this deployment explicitly references the same content; sharing a store parent is not permission. Model custom code is allowed input, not trusted launcher code. |
| Device access | Actual selected `/dev/nvidiaN`, `/dev/nvidiactl`, `/dev/nvidia-uvm`; `/dev/nvidia-uvm-tools` only if needed; individually required `/dev/nvidia-caps/nvidia-cap*` nodes. Resolve device identity/minors rather than treating GPU ordinal or a wildcard as authority. Open/read/write/ioctl access needed by CUDA is distinct from permission to execute a device. |
| Narrow read-only system views | Selected GPU PCI information under `/proc/driver/nvidia`, required driver version/parameters/capability metadata, resolved PCI topology paths in `/sys`, required CPU/node topology and specific self/runtime proc views such as maps/status, meminfo and CPU information. No administrative suspend/reset/power/bind writes. Self/worker views must not become blanket access to sibling proc files. |
| Read-only certificates | System CA bundle and its resolved targets only with `files` (network allowed). `files+network` gets no ambient CA or resolver configuration merely to satisfy a downloader. |
| Read-write | Deployment-private HOME/config, persistent compiler/kernel/JIT caches, temporary work, exact observation/rendezvous paths, declared private shared-memory objects and its own permitted log paths. Prefer the role's redacting log pipes over a file descriptor permitting reads. No role database, identity, credential, journal or unrelated log paths. |
| Denied content | Role state and credential files, other users' homes, the rest of the launching user's home, sibling models/caches and undeclared paths. Required helpers are copied to a separate verified read-only runtime tree, never exposed by allowing the state parent. |

The NVIDIA inventory comes from the [driver interface](https://download.nvidia.com/XFree86/Linux-x86_64/570.124.04/README/procinterface.html)
and [device documentation](https://docs.nvidia.com/datacenter/tesla/mig-user-guide/latest/device-nodes-and-capabilities.html),
not a certified universal manifest. Every actual driver/library/device/proc/sys
closure must be confirmed on each hardware tuple. Environment GPU visibility is
not a device security boundary. No selected-device guarantee is reported until
the actual opens/ioctls and denied selected-out devices are tested.

I choose **persistent private caches per deployment instance and installation +
driver/CUDA/hardware fingerprint**. A new fingerprint uses a new cache. No shared
writable kernel/JIT cache is allowed: saving hours of compilation does not justify
letting one deployment supply executable cache artifacts to another. Trusted,
verified preparation may seed each private cache by copying approved artifacts;
engines cannot publish into a shared cache. A read-only shared lower cache with a
private writable overlay is **not possible with Landlock alone**: it needs real
mount/overlay support or dependency-specific separate search/write paths, which
this release does not assume. Cache retention/cleanup follows deployment policy;
private caches still retain sensitive/executable data and consume disk.

All dependency knobs must point to those private areas: for example
`CUDA_CACHE_PATH`, `TORCH_EXTENSIONS_DIR`, `TORCHINDUCTOR_CACHE_DIR`,
`TRITON_CACHE_DIR`, `VLLM_CACHE_ROOT`, `VLLM_CONFIG_ROOT`, FlashInfer workspaces,
`DG_JIT_CACHE_DIR` and SGLang's declared cache directories. Names and completeness
are qualified per installed dependency tuple, not guessed from one engine family.
A runtime that requires writes beside installed code or a common cache is refused,
not granted the installation or home tree writable.

Landlock cannot grant create rights to just a future filename in a shared parent.
In particular, allowing creation under all of host `/dev/shm` to accommodate a
CUDA/LMCache filename is not deployment-private storage. An adapter must use a
qualified private directory, already-created exact objects with safe lifetime,
or the network backend's narrowly arranged mount view. Otherwise it refuses
`engine_isolation_ipc_unsupported`. Neither mode silently grants a shared parent.

**Residuals:** Landlock content denial is not hidden metadata or a fully read-only
mount. Stat, chmod and other metadata operations are not comprehensively covered;
already-open descriptors retain access. The descriptor sweep is therefore part
of the boundary. `/proc` still reveals process existence; no private PID view or
separate user is claimed. Landlock restricts ptrace-like access across its domain,
but before ABI 6 it does not scope same-user signals. ABI-6 scoping blocks signals
and abstract-socket connections out of the domain; it does not protect the engine
from an outside same-user process. Pathname Unix sockets are not mediated by the
older filesystem-content rights. `files` is not a network/IPC confidentiality
claim. Shared GPU driver access remains a substantial kernel attack surface.

### 4. Network: a strong promise, not a TCP-only badge

The engine may exchange traffic only through the role's declared serving,
keyed deep-park control (vLLM/SGLang) and observation channels. Internal workers
belong to the declared service group, not the host network. It may not initiate
outside connections, reach unrelated host services or expose a listener on a host
non-loopback interface. Private-namespace loopback is not host loopback.

I propose the following backend preference. All include the filesystem shim,
descriptor discipline and qualified seccomp policy. Backend selection may change
only between mechanisms satisfying the **same** promise; every rejection is
retained in the diagnostic. Exhaustion refuses the launch, never retries `files`
or `off`.

#### A. System-manager unit, no network namespace where possible

A separate transient **service** under the system manager owns the engine. A
scope is acceptable only for cgroup settings on an already gated child; execution
settings such as `RestrictAddressFamilies=` do not apply retroactively to a scope,
so the shim must apply equivalent seccomp there.

The namespace-free variant requires a native pathname Unix HTTP endpoint,
Landlock ABI 9 pathname-socket mediation, ABI-6 abstract scoping and no IP-based
worker/helper requirement. It uses `IPAddressDeny=any` with an empty allow list,
`RestrictAddressFamilies=AF_UNIX`, `SystemCallArchitectures=native`, and shim
filtering of socketpair/io_uring and descriptor acquisition. Landlock permits only
explicit outside-domain pathname observation sockets; sockets among descendants
of the same domain stay usable. The role connects to the engine's private HTTP
socket. No external connect or bind is needed by the engine.

`IPAddressDeny=any` plus `IPAddressAllow=localhost` is a useful namespace-free
IPv4/IPv6 packet restriction, but permits **every** loopback service and is not
this contract. Nor does it forbid a wildcard bind. It may be used only as an
additional restriction for a private-loopback namespace variant, not to label a
host-loopback launch `files+network`. No automatic host firewall changes or
privileged custom packet-filter project are added here.

The [systemd 255 resource manual](https://github.com/systemd/systemd/blob/v255/man/systemd.resource-control.xml)
says that IP filters apply to ingress/egress IPv4/IPv6 traffic and can have **no
effect** without kernel/container BPF support. Activated sockets have their own
filter attachment; inherited sockets are not assumed covered. Its
[execution manual](https://github.com/systemd/systemd/blob/v255/man/systemd.exec.xml)
says `RestrictAddressFamilies` filters `socket()`, not inherited sockets or
`socketpair()`, and documents unsupported architectures. The shim closes those
gaps; GPU/JIT compatibility precludes blindly using the server's generic filter.

A normal user manager can enforce native-architecture seccomp settings such as
`RestrictAddressFamilies` with no-new-privileges where seccomp works. Delegated
CPU/memory/pids controls can also work. That is **not** BPF privilege: a normal
unprivileged user manager cannot be relied on to load/attach the cgroup IP
filters. Mount/network isolation needs privileges or permitted user namespaces.
The [delegation guide](https://systemd.io/CGROUP_DELEGATION/) explicitly makes
controller delegation a request, not a guarantee. A privileged user manager is
eligible only after the same actual enforcement probes; no user-manager property
acceptance or `Delegate=yes` alone advertises this backend.

**On historically recorded 6.17 machines this namespace-free variant is not
available without a qualifying backport**, because pathname Unix-socket control
needs ABI 9. The supported administrator alternative is B's system-manager-made
network and limited mount namespaces, not a silent Unix-socket hole.

#### B. Private network namespace and Unix endpoint or relay

The system manager can create the private namespace with its own privilege,
without any user namespace created by the role user. This is the path designed
for machines that deny unprivileged namespaces. If there is no authorized system
manager, an unprivileged backend is eligible only after an actual UID/GID-map,
network and required mount setup probe succeeds under the role's real policy.
Do not recommend disabling distribution-wide hardening as automatic remediation.

The network namespace has only private loopback, no veth, routes to the host,
external interfaces or forwarded resolver. Native Unix HTTP sockets are preferred.
Otherwise a tiny owned byte-stream relay **inside that namespace** accepts the
role's private pathname Unix endpoint and connects only to the engine's leased
private-loopback port. A relay to an engine still on host loopback is not
confinement. The role uses Unix HTTP transport for readiness, inference, metrics,
park/wake and reload; control remains unavailable to router/ingress clients.

When ABI 9 is absent, network namespaces alone do not hide host pathname Unix
sockets. This backend therefore also requires a **limited private mount view**
containing only the declared runtime/model/driver/private paths and exact role
observation socket. Host `/run`, temporary/home socket trees and proc magic-link
routes to outside mount roots are not exposed. Read-only bind mounts of arbitrary
host socket directories are insufficient. The shim denies namespace/mount escape,
ptrace/process-vm/pidfd descriptor acquisition and io_uring setup; inherited root
and directory descriptors are closed. Abstract sockets are confined by the
network namespace and, where available, Landlock scope. Without this IPC boundary
or ABI-9 equivalent mediation, refuse. This narrowly needed mount/network setup
is stage 2, not stage 4's separate PID/IPC/user/container promise.

Actual same-user, same IPC-namespace shared-memory objects required by a qualified
recipe may be mapped by exact identity; host IPC need not be replaced. No blanket
host socket or `/dev/shm` mount is admitted to make a recipe work.

Upstream transport evidence is version-specific:

- vLLM [0.34.0](https://github.com/vllm-project/vllm/blob/v0.34.0/vllm/entrypoints/common/cli_args.py)
  and [0.33.0](https://github.com/vllm-project/vllm/blob/v0.33.0/vllm/entrypoints/common/cli_args.py)
  have `--uds PATH`, overriding host/port. Disable alternate frontend/gRPC listeners.
- llama.cpp [v1.1.0](https://github.com/ggml-org/llama.cpp/blob/v1.1.0/common/arg.cpp)
  uses `--host /path/engine.sock`, **not `--uds`**. The host list contains only
  this socket, not a mixture with TCP hosts.
- SGLang's serving fields in [0.5.21](https://github.com/sgl-project/sglang/blob/v0.5.21/python/sglang/srt/arg_groups/fields/serving.py),
  [0.5.22](https://github.com/sgl-project/sglang/blob/v0.5.22/python/sglang/srt/arg_groups/fields/serving.py)
  and [0.5.23](https://github.com/sgl-project/sglang/blob/v0.5.23/python/sglang/srt/arg_groups/fields/serving.py)
  expose host/port, not a public HTTP UDS option; [0.5.23 startup](https://github.com/sgl-project/sglang/blob/v0.5.23/python/sglang/srt/entrypoints/http_server.py)
  passes host/port to its HTTP server. Uvicorn's own UDS support is not SGLang
  support. Use the qualified relay, with alternate gRPC/sidecars disabled.
- TensorFold and custom UDS support is not established here. Their manifest must
  qualify native UDS or the same relay; never guess an upstream flag.

The namespace/relay/socket directory belongs to the surviving engine service,
not the role. It persists through role restart, parking and wake. Measure relay
copying, buffering, streaming, cancellation and backpressure rather than assuming
zero cost. A hostile engine may bind additional ports inside its private network;
there is no host interface or relay route to expose them. The public endpoint and
relay target remain pinned. This is not a claim that all private worker TCP ports
can be reduced to the HTTP lease.

#### C. Landlock TCP plus shim seccomp: rejected as sufficient alone

ABI 4 can allow TCP bind/connect only to the leased **port number**. A shim can,
without privilege, permit only AF_UNIX and AF_INET/AF_INET6 `SOCK_STREAM`, masking
`SOCK_CLOEXEC`/`SOCK_NONBLOCK` and allowing only protocol 0/TCP. This denies UDP,
raw/packet sockets, SCTP/MPTCP alternatives, AF_NETLINK and other families at
creation. It must cover `socketpair`, reject alternate syscall ABIs/socketcall,
close inherited sockets/rings and deny `io_uring_setup` so socket creation/connect
cannot bypass `socket()`. Offline engines need no DNS, netlink discovery or local
resolver connection; a runtime requiring one is incompatible, not an exception.

But this combination **still cannot enforce only this loopback endpoint**:
Landlock permits connecting to that port on a remote address and binding it to
`0.0.0.0`/`::`; classic seccomp cannot dereference sockaddr pointers to distinguish
those addresses. AF_UNIX also reaches unrelated pathname services before ABI 9.
An HTTP bind check after readiness does not contain malicious code's later binds.
The [kernel seccomp guide](https://docs.kernel.org/userspace-api/seccomp_filter.html)
explicitly forbids pointer dereference in classic filters. UDP denial and
io_uring denial close important gaps, but do not solve these address/IPC gaps.

I therefore do **not** count it as `files+network`, even on kernel 6.7 or newer,
and do not add a weaker user-selectable network level in this release. Optional
TCP restrictions under `files` may be reported as exactly that, not a network
badge. The namespace-denied target class can use `files` without administration;
strong network confinement needs the authorized manager or a genuinely working
namespace path. If neither exists, the refusal is the feature working as asked.

### 5. Offline by construction and incompatible combinations

| Concern | Required rule |
|---|---|
| Model-hub access | Before imports, set `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` for vLLM/SGLang and Python dependency users, completing issue 371's contract. Preserve native TensorFold's hub offline/update-check suppression and llama.cpp's `--offline`; do not invent a SGLang usage-statistics variable. These settings also apply in `files`; network permission is not permission for implicit model fetching. |
| Complete sources | Materialization verifies weights **and** tokenizer/config/template/processor files, approved custom code, drafter/projector/adapters and pinned dependency artifacts. A known missing artifact refuses before launch; a discovered startup dependency failure is a named confined-start failure with verified cleanup, never an unconfined retry. Licence/access approval belongs to source preparation. An engine requiring an online startup check is refused under `files+network`. |
| First-start downloads/build | Python vLLM/SGLang and their FlashInfer/DeepGEMM/Triton/Torch extensions can compile or fetch kernels depending on the installed tuple. Python TensorFold/custom dependencies may compile too; native TensorFold and a prebuilt llama.cpp are not presumed to need a runtime compiler. Audit each tuple. **Fetch/build preparation is explicit**, runs with network allowed and filesystem confinement, and writes only this deployment's private fingerprinted artifacts. It is never an automatic weakening inside a confined Start. Offline JIT from staged inputs may run confined. Otherwise refuse with the missing preparation action. |
| Telemetry and engine tracing | `files` keeps explicit telemetry/tracing policy and reports network allowed. `files+network` requires usage telemetry off and refuses configured engine tracing/exporters, remote caches and tool-server integrations. Role-owned tracing may continue outside the engine; this release does not add an exporter relay. A host-loopback collector is still a second service. |
| URL-valued multimodal inputs | Under `files+network`, refuse request-time URL inputs before dispatch with `engine_isolation_url_input_refused`; accept already-materialized supported inline inputs. No implicit role fetch/proxy or arbitrary local-file URL is introduced. |
| Multi-node groups | `files+network` refuses every group deployment as `engine_isolation_group_unsupported`, including a group currently placed on one machine. Dynamic NCCL/gloo/rendezvous listeners need a separate peer policy. `files` may run qualified group manifests but still displays ADR 0028's unauthenticated peer-transport warning. |
| LMCache and sidecars | In this release, external LMCache servers and other sidecars are refused under either non-off mode. They must not escape through a separately unconfined launcher. In-process libraries remain subject to the same files/offline/network contract; managed LMCache modes requiring a retained server or global shared-memory creation refuse. Supporting a declared confined helper group later requires its own PID evidence, cache/IPC lifetime and park/wake qualification. |
| Custom engines | Confine the manifest's actual program exactly like a built-in engine. Explicit, reviewed, fingerprinted extra path declarations are typed read/execute/read-write, limited to deployment-owned data or approved runtime dependencies, never role credentials/state or sibling roots. Undeclared paths, daemonization/ownership loss, outside IPC, network-required plugins or unsupported transports refuse, not auto-allow. |
| Installation builds | The runtime setting does **not** confine ADR 0044 installation jobs or change its standard/strict meaning. A later amendment there may reuse the shim with a distinct build policy. Its existing strict no-downgrade guarantee remains; no replacement of stronger namespace confinement by Landlock under the same label. Runtime preparation and the proposed ADR 0049 build phase must exchange artifact/policy receipts, but do not inherit an installation's protection claim. |

Preparation is third-party code with network access; the operator must approve
that fact explicitly. Files confinement does not make a downloaded kernel trusted,
and a fingerprint identifies bytes, not their safety. A malicious compiler's
output stays private to this deployment.

### 6. Ownership, observation, stop and deep parking

The shim's exec preserves existing PID/process-group evidence. The host role
continues observing host `/proc` and GPU process rows **outside** the engine's
filesystem boundary. Private network and limited mount views do not change host
PIDs. If observations become unreadable, memory/ownership remains unknown and
charged, never zero. No resource release follows a missing sample.

For manager launches, persist the opaque unit name, manager invocation ID,
cgroup identity and each actual engine/helper host PID with boot/start/group
evidence before releasing the gate. Never record a short-lived `systemd-run` PID
as the engine. Before any signal or manager stop, reconcile those identities and
membership; a unit name, cgroup path or occupied port alone is insufficient.
Explicit stop targets only that verified invocation and proves all owned processes
gone before releasing reservations. A reused/mismatched identity refuses with
`engine_isolation_ownership_unverified`; manager authority does not bypass the
existing signal evidence rule.

Packaged role units keep `KillMode=process`. Engine units are independent: no
`PartOf`, `BindsTo`, parent-death signal, `--die-with-parent` or stop propagation
from role restart. Their own explicit stop may use `KillMode=control-group` only
after the ownership check above. Recovery reattaches to the same invocation and
receipt, never launches a duplicate or destroys surviving cache/relay/socket
paths. Engine loss and a refusal remain distinct; ambiguous cleanup stays charged.

These two stages retain the role's host UID and IPC namespace. Host-backed weight
copies and shared-memory identity semantics are therefore not changed merely by
switching users or IPC namespaces. Existing unified-memory refusal of host-backed
parking remains: a backup in the same physical pool frees no memory. Narrow file
rules can still block necessary shared-memory/observation paths, so a recipe must
qualify them or refuse; unchanged UID/IPC is **not** proof of working park/wake.
The role's native Unix observation peer-UID check and SGLang descriptor-owner
check remain valid. Signal/abstract scoping must permit same-domain workers while
observation uses an explicit pathname channel.

Isolation adds to, never relaxes, **ADR 0012**: vLLM/SGLang per-launch inference
and separate admin credentials, key guard, binding validation and no privileged
control path through router/ingress remain mandatory. This ADR proposes an
additive local-transport amendment: an owned private pathname Unix socket, or
private-loopback control behind the owned Unix relay, qualifies as local;
public/off-host controls never do. TensorFold/llama.cpp do not acquire invented
per-launch key support, and custom key handling remains manifest-defined.
An engine knowing its own keys and running in a sandbox is not a
production-hardening claim for dangerous development-mode controls.

### 7. Protocol, effective status and web UI

This changes configuration, protocol and durable launch records, so it ships
only in the next minor release under ADR 0017. Negotiate `engine_isolation_v1`
for launch requirements, host minimum/capability detail, receipts and status.
Absent capability means no isolation support, not `off` support for a requested
protected deployment. Required placement/preflight refuses
`host_capability_missing:engine_isolation_v1` before download/preparation/launch
requests to an older host. Old-host launches remain possible only when the
resolved requirement is off and existing version gates permit them. Hosts repeat
kernel/backend/manifest checks per launch; cached capability advertisements do
not authorize a weaker execution after reboot or policy changes.

Status (text and JSON) includes:

- Deployment/default requested choice and source, host minimum, resolved desired
  requirement, launch-effective value, pending restart and launch policy digest.
- Mechanism (`landlock`, `system_manager_unix`, `system_manager_netns_relay`,
  `user_netns_unix` or `user_netns_relay`), actual ABI, handled filesystem/network
  rights, scoping flags, seccomp policy/architecture, IPC mediation and endpoint
  kind; verified unit/invocation reference where applicable.
- Each enforced boundary and its limitations: private writable cache/tmp,
  user separation false, private PID/IPC namespaces false, actual network/mount
  namespace state, driver/device manifest and offline/preparation receipt.
- **Each limit** as value, source, scope and `enforced | advisory | unavailable`:
  core dumps and open files; CPU, host RAM and task cgroup limits when available;
  cache disk, temporary space, shared memory and GPU memory. Admission/model/KV
  budgets are advisory, not cgroup or GPU-driver quotas. An inherited aggregate
  role limit is labelled aggregate, not per engine. Neither mode invents hard
  resource defaults or claims GPU-memory containment. A separately required limit
  without an enforcing mechanism refuses `engine_isolation_limit_unavailable`.
- Ordered backend rejection reasons and the terminal closed refusal code, reason
  and action text. No keys, full environment or private resolved paths in status.

The web UI uses the same fields: a deployment selector with `off`, `files`,
`files+network`, host floor/elevation explanation, host capability detail, a
next-launch warning, and requested/effective protection on deployment and process
details. It displays `Files confined; network allowed`, not a generic green
`Isolated` badge. Incompatible groups/sidecars/exporters are explained before
submission; the authoritative launch still rechecks them. A floor change shows
surviving weaker launches without retroactive badges or automatic restarts.

Illustrative future output (not an observed run):

```text
Deployment: local-chat
Isolation requested: files+network (deployment)
Host minimum: files
Required next launch: files+network
Effective this launch: files+network
Mechanism: Landlock ABI 6 + system-manager private network + Unix relay
Filesystem: content allowlist; private deployment cache/tmp; metadata not hidden
Network: no host/external IP; role Unix endpoint; private-loopback relay target
IPC: private socket mount view; selected shared-memory objects; same host IPC
Identity: same user; host PIDs; no private PID namespace
Limits: core=0 enforced; nofile=4096 enforced (engine)
        CPU/RAM/tasks=unavailable (no per-engine ceiling)
        cache/tmp/shm/GPU hard bytes=unavailable; admission budget=advisory
Restart required: no
```

A later config edit to `files` would change desired, not this receipt. A recovered
old process without a receipt shows `Effective this launch: not_recorded`.

### 8. Closed refusal catalogue

These are the complete new codes for this contract; detail is structured data,
not new code suffixes or raw engine exceptions. Validation uses the first failed
prerequisite; network selection records every attempted backend before returning
the most actionable terminal reason. All launch refusals include **“The engine
was not started.”** A startup artifact failure after exec instead says **“The
confined start failed”**, records cleanup state and never claims no process ran.
Request refusals do not stop an existing engine. Existing non-isolation errors
retain their existing codes.

| Code | Reason text | Action text |
|---|---|---|
| `engine_isolation_value_invalid` | The isolation value is not supported. | Choose off, files or files+network supported by this release. |
| `host_capability_missing:engine_isolation_v1` | This host cannot enforce the isolation launch contract. | Upgrade the host before placing this deployment there. |
| `engine_isolation_landlock_unavailable` | Landlock is missing, disabled or blocked by host policy. | Ask the administrator to enable Landlock; do not lower the host minimum implicitly. |
| `engine_isolation_landlock_abi_too_old` | Landlock ABI {actual} lacks required feature {feature}, which needs ABI {required}. | Use a supporting kernel/backport or another complete eligible network backend. Files still requires ABI 3. |
| `engine_isolation_no_new_privs_unavailable` | No-new-privileges could not be set. | Correct the host launcher policy before retrying. |
| `engine_isolation_seccomp_unavailable` | The required seccomp filter or native syscall ABI cannot be enforced. | Enable supported seccomp/architecture policy; do not bypass filtering. |
| `engine_isolation_manager_not_configured` | System-manager engine authorization is not installed. | Ask the administrator to install the restricted engine-manager integration. |
| `engine_isolation_manager_denied` | The system manager denied this owned engine-unit operation. | Correct the role's narrowly scoped authorization; do not grant unrestricted service creation. |
| `engine_isolation_bpf_unavailable` | The manager cannot attach or verify the required IP filters. | Enable cgroup-v2/BPF enforcement or configure a complete namespace backend. |
| `engine_isolation_namespace_denied` | Required network or socket-mount namespace setup was denied. | Use the authorized system-manager namespace backend or an administrator-approved launcher policy. |
| `engine_isolation_network_unavailable` | No backend can enforce role-only traffic; TCP-port rules alone are insufficient. | Configure a complete manager/namespace backend. The requested protection is not downgraded. |
| `engine_isolation_ipc_unsupported` | Unrelated host sockets or shared-memory paths cannot be excluded for this recipe. | Use a qualified private-path recipe/backend; never allow the shared parent. |
| `engine_isolation_policy_invalid` | A path, descriptor or policy fingerprint is undeclared, unsafe or changed. | Re-resolve the approved runtime/path manifest and retry with matching artifacts. |
| `engine_isolation_gpu_unavailable` | Required selected GPU devices or matching driver files are not available under this policy. | Correct and qualify the selected GPU manifest; do not expose all devices. |
| `engine_isolation_transport_unsupported` | This engine has neither a qualified Unix endpoint nor a compatible private relay recipe. | Use a qualified transport recipe/build. |
| `engine_isolation_source_incomplete` | The local source lacks required artifact {safe_relative_name}. | Materialize the complete pinned model/dependency source before retrying. |
| `engine_isolation_preparation_required` | The runtime needs unstaged build inputs or writable private build artifacts. | Run explicit network-enabled, files-confined preparation, then retry offline. |
| `engine_isolation_offline_unsupported` | This recipe requires network access during serving/startup. | Select a qualified offline recipe or explicitly change policy if the host floor permits. |
| `engine_isolation_exporter_conflict` | Engine telemetry/exporters require an undeclared network channel. | Disable engine reporting/exporters; role tracing may remain enabled. |
| `engine_isolation_group_unsupported` | Network confinement does not support multi-node group peer transports. | Use an ordinary deployment or wait for a separately approved peer policy. |
| `engine_isolation_sidecar_unsupported` | This isolated launch requires an external sidecar or retained LMCache server. | Disable that feature or select an approved non-isolated policy if the host floor permits. |
| `engine_isolation_limit_unavailable` | Required limit {limit} has no verified enforcing mechanism. | Configure the relevant controller/quota or remove only that separately required limit. |
| `engine_isolation_ownership_unverified` | The recorded launch/unit/process identity cannot be verified. | Inspect/reconcile owned processes; retain accounting and send no unverified signal. |
| `engine_isolation_setup_failed` | Confinement setup or its enforcement receipt failed before exec. | Correct the named setup operation and retry; no unconfined retry is made. |
| `engine_isolation_url_input_refused` | This request would make the engine fetch a URL under network confinement. | Supply a supported inline/materialized input instead. |

Example refusal, illustrative rather than an observed result:

```text
engine_isolation_network_unavailable:
  files+network was required. No complete network backend is available.
  system manager: engine_isolation_manager_not_configured
  user namespace: engine_isolation_namespace_denied
  Landlock TCP + seccomp: address and pathname-socket isolation incomplete
  The engine was not started.
  Action: ask the administrator to install the restricted engine-manager backend.
```

### 9. Administrator installation contract

`files` needs no administrator authorization when Landlock is enabled. Strong
network confinement must not assume a service's ordinary user can create
privileged transient units. Merely running the role as a system service, adding
`Delegate=yes`, or setting `NoNewPrivileges=yes` grants no such D-Bus authority.

For the privileged backend, I propose an optional **root-owned engine-manager
broker service**, using the system manager to create exact transient services.
The administrator installs/enables it once and authorizes only the packaged
host/standalone role unit. The broker accepts a bounded launch ID/policy receipt,
not arbitrary unit properties, executable strings, paths or UIDs. It fixes the
engine User/Group to the existing role identity, the checked shim executable,
allowed unit-name prefix/slice, confinement profile and restart-survival policy.
It validates the launch policy and canonical artifact roots itself before unit
creation. It permits inspection/stop only for recorded owned invocations.
The role remains non-root with an empty capability set.

Authorization checks the caller's Unix peer PID/start identity against the
system manager's **role MainPID/invocation**, not just the shared UID; an engine
must not impersonate its role to this broker. Broker/socket/manager descriptors
are excluded from engine inheritance. The broker's manager authority does not
extend to arbitrary services or caller-chosen property changes. No role-wide
`manage-units` polkit grant, unrestricted sudo/systemd-run or privileged Docker
socket is prescribed. A future direct-polkit integration would have to prove
these same argument/property restrictions; matching only the unit-name prefix
is insufficient.

The install guide must explain the one-time administrator step, generated
root-owned policy/service files, role-unit authorization, persistent engine
slice/cache/runtime lifetime, cgroup-v2/BPF/kernel requirements, namespace-denied
fallback to the **privileged** manager, and how to revoke authorization without
killing surviving engines. It must offer a preflight proving actual denial of
forbidden traffic, not just accepted properties or a successful `/bin/true`.
An ordinary user-service installation without that step remains eligible only
for `files` or a genuinely available complete unprivileged namespace backend.
This ADR specifies the guide requirement; it does not publish commands for an
unimplemented broker as if they existed.

### 10. Qualification gates before any hardware claim

No source inspection, shell probe, CPU/Fake test or successful health check
qualifies this feature. For **each supported build/dependency/driver tuple** in
vLLM, SGLang, native and retained Python TensorFold, llama.cpp and representative
custom engines, test `off`, `files` and `files+network` on discrete GPU memory
and GB10-class unified memory. Record CPU architecture, kernel/ABI, manager,
backend, source/model pins, memory sizing and every effective limit. TensorRT-LLM
remains held out; this ADR does not re-enable or qualify it.

Required evidence, on separately authorized idle hardware:

1. Start and serve real requests, streaming and cancellation under every claimed
   level/backend. Confirm selected GPU access, driver/library closure and denied
   selected-out GPU/device access. Record refusals separately from supported runs.
2. Cold/private-cache first build and first start, explicit online preparation,
   offline rebuild from staged inputs and warm start. Exercise missing tokenizer,
   template/processor/custom-code/cubin artifacts and cache fingerprint changes.
   Measure compile time, disk duplication, temporary bytes and peak host/GPU RAM.
3. Park/wake, weight reload, supported host-backed parking on discrete memory,
   existing unified-memory refusals, and all declared observation/shared-memory
   paths. LMCache/sidecar combinations must return the specified refusal under
   non-off modes and leave no unconfined helper; any later support needs real
   cache hit/retrieval and sleep/wake evidence, not a server health response.
4. Role restart with engines/relay/manager invocation alive; safe reattachment,
   matching PID/group/cgroup/receipt, explicit stop and complete gone evidence.
   Denied/missing observations retain charges. Simulate reused identities only
   with owned test processes, never arbitrary host signals.
5. **Negative tests from inside the engine's actual confined process/domain**:
   role credential and sibling-model/cache content reads fail; model/code writes
   and truncation fail; unintended inherited descriptors are absent; outbound
   TCP to the leased port on a remote address, UDP, IPv6, raw/packet/netlink,
   foreign loopback and pathname/abstract Unix services fail. Test io_uring and
   alternative syscall ABIs, descriptor passing/pidfd acquisition and proc escape
   paths. Another host-port bind must fail in the host-network-free variant; in
   a private namespace prove extra private binds have no host-facing interface
   or relay route. Include wildcard binds, not just another numeric port.
6. Under `files`, prove network is explicitly still allowed and report metadata,
   process-list and pre-ABI-6 signal residuals rather than testing a stronger
   promise than the mode makes. Test all catalogue refusals before engine exec
   where applicable, plus confined-start cleanup for late missing artifacts.
7. Compare matched off/isolated runs with identical recipe and cache state. I
   propose a gate of **at most 3% lower steady-state throughput and at most 5%
   higher p95 TTFT/inter-token latency**, using repeated paired runs and enough
   samples that uncertainty does not cross the threshold. Report startup/build,
   park/wake and relay latency separately, not hidden in throughput. A result
   outside tolerance or too noisy blocks an “unchanged performance” claim; report
   the measured result and seek explicit owner approval of any release exception.

Implementation acceptance must extend T21–T22 (protected engine controls), T16,
T20 and T33 (lifecycle/ownership), T23–T29 (resource accounting), T34 (version
skew), T37 (security boundaries), T41–T42 (TensorFold/llama.cpp), T44 (custom
engines), T45 (LMCache), T48 (tracing) and T40 (performance), with new
configuration/status/UI and confinement-negative tests. Those tests prove the
contract, not native engine qualification.

### 11. Later stages: designed for, not built now

Stage 3 adds a separate host user, preferably per deployment rather than one
shared engine UID. It reuses policy/receipt, manager invocation, path manifests,
private caches and refusal negotiation, but must redesign descriptor ownership,
observation peer-UID checks, ACLs and stop authority before changing identity.
Dynamic UID reuse needs manager-owned persistent storage, not guessed ownership.

Stage 4 adds full private mount/PID/IPC/network views or a container per engine,
explicit GPU injection and genuinely enforced requested resource limits. It
reuses the transport, service-group lifetime, fingerprints and evidence model,
not a label inferred from “container.” A container needs its own pinned image,
NVIDIA mapping, recovery and qualification policy. Neither stage removes the
shared kernel/driver or promises a hard GPU-memory quota without evidence.

## Consequences

Filesystem confinement remains usable without privilege or namespaces. Network
confinement ships in the same release, but some machines require a one-time
administrator setup; others must refuse it. That is preferable to silently
calling TCP-port filtering a complete boundary.

Private caches multiply build time and storage. Refusing groups, external
sidecars and engine exporters makes the first strong network contract narrower
than today's unconstrained feature set, but does not weaken its promised
protection. A transport-aware role and a small privileged manager integration
add lifecycle/audit work. Same-user metadata, process visibility, shared GPU
resources and denial of service remain explicit limitations.

## Alternatives considered

- **A container per engine now:** stronger process/mount/IPC packaging is useful,
  but image provenance/distribution, NVIDIA injection, endpoint/identity mapping,
  cache lifetime and stop/recovery are additional product contracts. Rootless
  containers still depend on permitted user namespaces. Defer the full container
  contract, not network confinement.
- **Unprivileged namespaces only:** rejects known target machines without offering
  a privileged manager path. Availability must be probed; it is not a universal
  runtime requirement.
- **Landlock TCP plus seccomp alone:** useful reductions, but no destination/bind
  address check and, on older ABIs, no pathname-socket boundary. Reject it as the
  strong network level rather than weaken the name.
- **Do nothing and document systemd hardening:** outer unit/container hardening
  still exposes role credentials and sibling contents to same-user engines and
  cannot filter one engine without filtering its role. It does not meet the
  owner's two-stage next-minor decision.
- **Shared writable build caches:** fewer cold compiles but cross-deployment
  executable-cache poisoning. Choose private caches despite the cost.

## Owner approval questions

The release, opt-in/off default and required/no-fallback semantics are already
settled. The remaining approval choices are:

1. Approve private deployment-instance/fingerprint caches despite repeated long
   compiles, rather than a shared writable build cache?
2. Accept rejecting standalone seccomp + Landlock TCP as insufficient, and the
   one-time restricted system-manager integration for namespace-denied machines?
3. Approve refusing groups under `files+network`, external LMCache/sidecars under
   either non-off mode, engine exporters and request URL inputs under network
   confinement, rather than adding exceptions now?
4. Approve the private Unix local-control amendment to ADR 0012, the proposed
   setting/floor transition, and the 3% throughput / 5% p95 latency claim gate?
