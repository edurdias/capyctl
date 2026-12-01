# ADR 0019 — Discrete NVIDIA GPUs and a network inference endpoint

**Status:** Accepted (owner decisions A and B, 2026-09-25, and the owner's decisions on PR #38
the same day).
**Amends:** `SPEC.md` §6.2 (`host_backed` is supported, and the default, where device memory is
distinct from host RAM), §7.2 (a `device` domain per GPU beside a `distinct` system domain),
§13.3 (the inference listener may be reachable from the network, behind its key), §15.1 (a
sanctioned rewrite of an administrator document, withdrawn on 2026-09-29), §15.2 (listener defaults), §16.2 (a
discrete-host resource policy), §16.5 (the generated inference bind), and §20 T26 and T37.
**Related:** ADR 0007 (phase-aware admission, resident credit), ADR 0010 (declared park tiers),
ADR 0012 (deep parking default-on, engine listener protections), ADR 0013 (instances and
placement), ADR 0014 (deployment engine configuration, derived budgets), ADR 0017 (capability
gating). Design: `docs/specs/2026-09-25-discrete-gpu-and-network-endpoint-design.md`.

## Context

mllm was built and verified live on hosts whose device and system memory are one physical
pool (GB10, `memory: unified`). Every memory reading came from `/proc/meminfo`: standalone
published one `unified` domain sized from host RAM, the launch check refused any policy
that was not exactly one unified domain, and a process's GPU memory and anonymous RSS were
summed into one resident credit.

On a machine with a 16–32 GB discrete card and 32–128 GB of RAM, standalone therefore
admitted against host RAM. The switch planner saw room for a second model and evicted
nothing, the launch check saw free RAM and passed, and the second engine then failed or
stalled in CUDA allocation on a full GPU. The planner and the launch check agreed with each
other and both disagreed with the hardware. A remote host with such a card was refused
outright, because its observation was unknown.

Separately, the inference endpoint was loopback-only on both roles. A home user could not
reach their models from a laptop or a Tailscale peer without building a proxy. The router
already enforced a constant-time bearer key (SPEC §13.3, T37), so opening the listener was
mostly a configuration and warning problem, with one defect to remove first: standalone
fell back to a constant key, `mllm-local`, when it created credentials on a boot and could
not read them back.

## Decision

### 1. Detection

One bounded collector (`mllm_agent::gpu_memory`), shared by standalone and the host agent,
runs `nvidia-smi --query-gpu=index,uuid,pci.bus_id,name,memory.total,memory.used,memory.free
--format=csv,noheader,nounits` from a fixed absolute path (`/usr/bin/nvidia-smi`, then
`/bin/nvidia-smi`) with a cleared environment, stdin closed, stderr discarded, a 3 s bound
and at most 64 KiB of output. No NVML binding and no new crate. Parsing is closed: a
malformed row, a duplicate index or UUID, or `used + free` above `total + 64 MiB` invalidates
the whole sample. A row whose memory fields read `[N/A]` or `[Not Supported]` is an
integrated device (the GB10 reports its memory that way); nothing is inferred from a
product name. The host shape follows: no GPU; `Unified` (all integrated, unchanged);
`Discrete` (one or more discrete devices); mixed integrated and discrete is refused at boot
with `unsupported_gpu_topology`.

The host agent samples on its own thread every second and keeps the last reading; a reading
older than 5 s counts as unobserved. The session loop never runs `nvidia-smi` inline, so a
slow sample cannot delay a heartbeat.

### 2. The `device` domain

`resource_policy.domains.<name>.memory` gains `device`. A device domain names exactly one
device (`device: gpuN`), that device maps to it, and no other device does. `host_kv_limit`
is refused on a device domain (host-KV lives in RAM). A policy declares at most one
`unified` domain, and a policy with a `unified` domain declares no `device` domain
(`unsupported_gpu_topology`). A discrete host declares one `distinct` system domain (host
RAM) and one device domain per GPU. Existing unified documents are unchanged and keep their
stored identity and digest: the stored `device` field is serialized only when present.

Standalone derives its policy from the observation. Unified hosts keep today's shares
(managed 50 %, reserve 20 %, parked 25 %, host-KV 10 % of RAM). On a discrete host the
system domain takes the same shares of RAM, and each GPU's domain `gpuN` has
`free_reserve = max(1 GiB, 8 % of total)`, `managed_limit = total − reserve` and
`parked_limit = min(2 GiB × max_parked, 25 % of total)`. The reserve absorbs a desktop
compositor on a workstation card; memory already used at boot lowers availability through
the ordinary observation.

A remote host declares the same shape in `host.yaml`. `mllm validate config` checks the
rules offline; the agent checks the declaration against the observation at start (every
device domain's device observed, `managed_limit + free_reserve` within the observed total,
the UUID matching the inventory) and refuses to start with `device_policy_mismatch`
otherwise.

### 3. Derived budgets charge both domains

On a host whose selected device maps to a device domain, `derive_resources` produces two
allocations per phase:

| Phase | Device domain | System domain |
|---|---|---|
| cold | startup peak (at least the request) | engine host overhead |
| ready, parking, wake | request | engine host overhead (parking and wake also carry the `host_backed` copy) |
| parked (`host_backed`) | parked device residue | engine host overhead + weights copy |
| parked (`deep`) | parked device residue | engine host overhead |
| parked (`restart_only`) | 0 | 0 |

The engine host overhead is the placeholder `ENGINE_HOST_OVERHEAD_PLACEHOLDER_BYTES`
(4 GiB) and the parked device residue `PARKED_DEVICE_RESIDUE_PLACEHOLDER_BYTES` (1 GiB),
both labelled `derived` until a first run measures them. The unified placeholder
`PARKED_RESIDUAL_PLACEHOLDER_BYTES` (2 GiB) is unchanged. The `host_backed` weights copy is
1.5 times the checkpoint's weight bytes (`HOST_BACKED_COPY_FACTOR`: pinned host memory is
rounded up per tensor; measured live at 1.37 times with vLLM 0.29 on two models), charged on
the system domain as parked residue, so it counts against the system `parked_limit` as well
as `managed_limit`. SGLang's weights CPU backup holds the copy for the engine's whole life,
and so does vLLM 0.29 in practice (level 1 frees its backup tensors on wake, but the pinned
allocator keeps the memory; measured live), so a `host_backed` deployment carries it in
every phase on both engines. A host-KV budget charges the system domain, never the device
domain.

A deployment that states no memory gets a device request of `weights × 1.10 + kv_cache`,
with `kv_cache = min(4 GiB, 25 % of the device managed limit)`. A vLLM request is at least
75 % of the card: vLLM 0.29 with CUDA graphs needs `--gpu-memory-utilization` of at least
0.75 to start a 4B model on a 16 GB card (observed on the discrete-GPU laptop host). The
device domain, and a unified pool alike, is charged the request plus the engine's CUDA
context and graphs, which it holds beyond the request (a 1.25 GiB placeholder for both
engines, recorded in each revision so one frozen before the charge re-derives without it; measured live, vLLM
0.29 held 13.2 GiB against a 12.0 GiB request), so the planner, admission and the launch
check judge what the engine really holds. A request whose charge is larger than the device
managed limit is refused at deploy with `insufficient_device_memory`, before anything is
stored. Unknown weights (a Hugging Face or
HTTP source not yet downloaded) are accepted provisionally and re-resolved once the
checkpoint digest measures them (ADR 0014 §7). A declared KV cache
(`local_engine.kv_cache`, `--kv-cache`, `MLLM_KV_CACHE_BYTES`) is honoured within the
device budget or refused with the same code; it is never ignored. Explicit `resources:` on
a discrete host must name the system domain too, or they are refused
`missing_system_allocation` (SPEC §16: omission is not unlimited). A deployment written for
`domain: unified` does not place on a discrete host; derived budgets are the portable form.

### 4. Observation, residents and the launch check

- **Observation.** The system (or unified) domain keeps the `/proc/meminfo` reading. Each
  device domain is reported from the collector (`capacity = total`, `available = free`). A
  device missing from a fresh sample is unknown: admission on that domain closes
  (`device_unobserved`, SPEC §7.2) and every existing reservation stays charged.
- **Residents.** On a discrete host a process's GPU bytes are credited to the device domain
  its device maps to and its anonymous and shared RSS (`RssAnon` + `RssShmem`) to the
  system domain; on a unified host the two are summed as before. Found live on a 16 GB
  card: a `host_backed` copy is pinned host memory, which the kernel counts as shared, not
  anonymous (vLLM's parked copy of Qwen3-4B was 11.2 GB of `RssShmem` beside 1.9 GB of
  `RssAnon`). A settled parked owner is credited too (its residue and its copy are in
  use). A park or a wake is charged only what it adds beyond the owner's own charge, and a
  domain it adds nothing to is not judged on free memory. These are one rule on every
  host shape (decided 2026-09-26: mllm behaves the same on discrete GPUs and unified
  memory; only which sampled figure counts differs, because the hardware pools the memory
  differently). The credit stays bound to the recorded runtime identity (ADR 0007),
  and every allocation of a multi-domain footprint is credited.
- **Admission and switching** keep their algorithms; the device domain is simply the
  binding constraint on a small card. Two models whose device requests do not fit together
  produce a victim even when their host RAM fits.
- **Launch check.** Every domain of the cold footprint is checked against its own source:
  declared, within `managed_limit`, the limit within the observed capacity, and
  `bytes + free_reserve` within the observed availability. It refuses with
  `insufficient_memory` for a system or unified domain and `insufficient_device_memory` for
  a device domain; an unobservable device is uncertain, never a pass. The fresh GPU sample
  is taken before the host journal lock is acquired, never while holding it. A co-residence
  check covers every domain.
- **Engine sizing.** vLLM renders `--gpu-memory-utilization` as the device request's share
  of the card, rounded up to a whole percent, between 0.75 and 0.99 (for a declared request,
  see the amendment of 2026-10-30), beside
  `--kv-cache-memory-bytes`. SGLang's static fraction is computed against the device total,
  passed in the launch as `device_total_bytes`, instead of `MemAvailable` (this closes ADR
  0014 open issue 2 for discrete devices, subject to live evidence).

### 5. Three residency tiers on a discrete host

| Tier | Park | Wake | Device after park | Host RAM after park |
|---|---|---|---|---|
| `host_backed` | weights copied to pinned host RAM, KV dropped | weights copied back, KV reallocated, prefix cache reset | residue | weights copy |
| `deep` | weights and KV dropped | weights reloaded from disk | residue | overhead only |
| `restart_only` | never parks; eviction stops it | cold start | 0 | 0 |

- **vLLM `host_backed`** launches with `--enable-sleep-mode` and parks with
  `POST /sleep?level=1`; it wakes with `wake_up?tags=weights`, then `tags=kv_cache`,
  `reset_prefix_cache`, `is_sleeping` false and the probe. No `reload_weights` call is
  made: the adapter answers the reload step from the level-1 restore's evidence, so the
  coordinator's persisted step sequence is unchanged.
- **SGLang `host_backed`** launches with `--enable-memory-saver` and
  `--enable-weights-cpu-backup`; park is `release_memory_occupation`, wake is
  `resume_memory_occupation` (restoring the weights from the pinned copy), then
  `flush_cache` and the probe. No `update_weights_from_disk` call is made. mllm's saver
  binding accepts the weights backup only for a `host_backed` launch.
- **Default.** A deployment that states no residency gets `restart_only` when its profile
  opted out of deep parking. Otherwise, on a discrete host, it gets `host_backed` when the
  weights copy plus the engine host overhead fits the system domain's parked room (the
  smaller of its `parked_limit` and `managed_limit`), and `deep` when it does not or when
  the weights are not known yet. On a unified host it gets `deep`. The rule is one function
  (`mllm_config::deployment_defaults::default_residency`), used by standalone's template
  and by every deployment on every role. A re-resolution with measured weights chooses
  again.
- **Unified hosts.** `host_backed` stays refused at resolution there
  (`host_backed_unavailable`, ADR 0010 decision 5: the copy would free nothing). A declared
  `host_backed` whose copy exceeds the system domain's parked room on a discrete host is
  refused with the same code.
- **When a copy does not fit at switch time.** The switch planner parks a victim when its
  parked footprint still fits after the switch and stops it otherwise, never silently
  parking `deep` and never overcommitting. "Fits" is the smaller of the ledger's room and
  the host's fresh observation (free memory plus what the victims' sampled processes
  return, less every charge and the free reserve), the rule the arm applies, so a copy that
  memory other programs hold leaves no room for is planned a stop up front. The victim set
  is the ledger's; nothing is released on the observation alone. A switch park the arm
  still refuses for memory is refused `parked_capacity` on every host shape and the victim
  is stopped. The switch record says which:
  `released: parked`, `released: stopped (no room to park)` or `released: stopped`. A
  `deep` victim whose parked residue would not fit beside the waiting instance (in the
  unified pool, or on the card of a discrete host) is stopped for the same reason.
- **Capability.** A `host_backed` launch is gated on the engine's parking capability like
  `deep`: a build whose probe lacks it is refused before any effect with
  `capability_missing:deep_park` (the existing capability, whose hint names parking of
  either tier and `restart_only`), not with a new code.
- **SGLang ModelOpt (NVFP4) checkpoints** are refused `capability_missing:deep_park` for
  `host_backed` as for `deep`: a wake of such a checkpoint is unproven, so it fails closed
  and those deployments stop instead of parking.

### 6. One GPU per model; mllm picks the GPU

Every observed discrete GPU is published as device `gpuN` (N is the driver index at boot)
with its own device domain `gpuN` and its physical UUID. A deployment that pins no device
is resolved once per GPU of the host; placement evaluates each (host, GPU) pair and picks,
on the chosen host, the GPU where the instance fits with the most headroom (ties by index;
a stopped instance's last GPU wins when it fits). When none fits, the switch planner
evicts per GPU and takes the GPU whose minimal victim set is smallest, then least recently
used, then the lowest index; only owners charged on that GPU's domain are candidates. The
chosen GPU is recorded with the instance (store schema v37, forward-only). A deployment
pins a GPU with `devices: [{id: gpuN, sharing: shared}]`; placement then considers only that
GPU. An instance started through a path that does not place it runs on the lowest-index GPU.

Both engines are pinned to the chosen GPU on every multi-GPU or device-domain host, never
given all GPUs: by `CUDA_VISIBLE_DEVICES=<UUID>` when the UUID is published, else by index
with `CUDA_DEVICE_ORDER=PCI_BUS_ID`, and the launch is refused when neither is known. A
deployment naming two or more devices, or `tensor_parallel > 1`, is refused
`multi_gpu_unsupported` ("one GPU per model in 0.1.0; tensor-parallel and multi-device
models are planned after 0.1.0").

### 7. Remote hosts: capability `device_memory_domains`

A host reports device domains as `DomainObservation` entries with `kind: "device"` and
`device_id` (field 9), and splits each resident as `ProcessResidency.device_bytes`
(field 5) and `host_bytes` (field 6), beside the existing `resident_bytes` (their sum).
These additions and launches whose footprint and chosen GPU name a device domain form one
ADR 0017 capability, `device_memory_domains`. The server places a device-domain footprint
only on a host that declared it; any other host is refused
`host_capability_missing:device_memory_domains` before anything is sent. A remote unified
host keeps exactly its previous credit and needs the capability for nothing.
`PROTOCOL_VERSION` and the command encoding version do not change.

### 8. The inference listener binds all interfaces

- **Default.** The inference listener of both the server and standalone defaults to
  `0.0.0.0:8443` (one shared default, `mllm_config`). The standalone validator accepts any
  non-multicast socket address with a non-zero port for inference; IPv6 (`[::]:8443`) is
  accepted.
- **Narrowing.** The address follows the settings rule: `--listen <addr:port>` on
  `mllm start server` and `mllm start standalone`, then `MLLM_INFERENCE_ADDR` (read by both
  roles; `MLLM_STANDALONE_INFERENCE_ADDR` is still read, with a deprecation warning), then
  `listeners.inference.bind` (`server.listeners.inference.bind` in standalone), then the
  default. `--set` and `MLLM_SET__…` apply on top, as for any setting.
- **One-time migration (removed before 0.1.0).** This release first rewrote a document
  stating `127.0.0.1:8443` to `0.0.0.0:8443` on its first start. The owner removed that
  migration on 2026-09-29, before the first public release: fresh state could not tell an
  earlier generator's default from an operator's explicit choice, so an operator who set
  loopback before the first start had it widened. A stated inference bind is now always
  honoured, and `0.0.0.0:8443` is only the default of newly generated documents.

- **TLS.** The inference listener serves plain HTTP. That is acceptable on loopback and
  over Tailscale, which encrypts the path; beyond a private network a TLS reverse proxy in
  front of a loopback or tailnet bind is required. mllm does not terminate TLS in 0.1.0.

### 9. Authentication stays on unless turned off explicitly

The API key is required by default. It is turned off in exactly three ways:
`listeners.inference.authentication: none` in the document, `--no-inference-auth` for one
run, or `MLLM_INFERENCE_AUTH=none` (flag over variable over document). When the effective
bind is not loopback and authentication is off, the role prints to stderr, before it accepts
connections:

```
WARNING: the inference endpoint on 0.0.0.0:8443 accepts requests without an API key.
Anyone who can reach this address can use your models and GPU.
Set listeners.inference.authentication: api_key, or bind to 127.0.0.1 or a Tailscale address with --listen.
```

A loopback bind without a key prints nothing. `mllm status` repeats it as
`inference: unauthenticated on <addr>`, read from the management view
`GET /management/v1/inference-listener`. The constant `mllm-local` key is removed:
credentials that cannot be read, including ones created on this boot, stop the start
(`MissingCredentials`). The key is never printed or logged; it lives only in the
owner-only credentials file.

### 10. Management and engines are unchanged

The management listener stays on loopback with its admin token (any loopback port, in
standalone set with `--management-listen` or `MLLM_MANAGEMENT_ADDR`); remote administration
is `ssh` plus the local CLI. A server's bootstrap and control listeners keep mutual TLS.
Engine listeners stay on loopback with per-launch keys and mllm's key-guard middleware (ADR
0012); the router remains the only path from the network to an engine and forwards only
the allowlisted inference routes. The router's constant-time key comparison, method and
path allowlist, header stripping and queue bounds apply unchanged on every bind.

> **Amended by [ADR 0040](0040-web-ui.md) §1–§3** (owner decisions 2026-10-27). With the
> opt-in `remote: true` the management listener may bind off the box, over plain HTTP, for
> the built-in web UI; off the box the only management credential is a browser session, and
> the admin bearer token is still accepted only from loopback or the connection's own local
> address.

### 10a. Upgrading a generated policy whose machine changed shape

Decided 2026-09-25. Standalone generates its host's resource policy from the
machine it observes. A release that reads the machine differently (0.1.0-rc.4 recorded a
discrete-GPU machine as one `unified` domain) must not refuse to start. On the first start
that observes a different shape (or another engine port range), the generated policy is
replaced, under the accounting rules every other change follows:

- every deployment still holding memory under the previous policy is stopped by the
  ordinary Stop first; only its verified cleanup releases the charge. Nothing is released on
  the observation alone. A Stop that cannot prove its engine gone within the drain bound
  plus one minute keeps the reservation, and the start is refused naming the deployment
  (the next start retries);
- the policy, the host's ledger keys and the ledger epoch change in one transaction, journaled
  as `host_resource_policy_migrated`;
- each deployment resolved against the previous policy is accepted again from its stored
  document as a new revision for the new shape; one that does not resolve there (for
  example a file that names the `unified` domain), or that has no stored document, is listed
  with the instruction to deploy it again;
- the role prints one notice for the migration; the next start finds the policy current.

No running engine is kept across the change: every frozen revision names the policy
context it was resolved against, so an engine charged under the old context could no
longer be parked or stopped through it. An enrolled host's policy is written by its
operator and is never replaced: a changed shape is refused at publication with the recorded
and declared domains and what to do (restore the recorded domains, or stop everything on the
host and enroll the machine again as a new host).

### 11. Closed codes

| Code | Where | Meaning | CLI exit |
|---|---|---|---|
| `insufficient_device_memory` | deploy, launch check, placement status | the device domain cannot hold the allocation with its reserve | 4 |
| `device_unobserved` | admission, status | a device domain has no fresh observation; admission is closed on it | 4 |
| `device_policy_mismatch` | host start, validation | the declared device domain does not match its rules or the observed GPU | 2 |
| `unsupported_gpu_topology` | host and standalone start, validation | integrated and discrete GPUs mixed, or a unified domain beside another unified or a device domain | 5 |
| `missing_system_allocation` | resolution | explicit resources on a discrete host omit the system domain | 2 |
| `multi_gpu_unsupported` | resolution | more than one device, or tensor parallelism, in one deployment | 5 |
| `host_backed_unavailable` | resolution | `host_backed` on a unified domain, or a copy larger than the system domain's parked room | 5 |
| `capability_missing:deep_park` | launch | a `host_backed` (or `deep`) launch on a build whose probe lacks parking, or an SGLang ModelOpt checkpoint | launch refusal |
| `host_capability_missing:device_memory_domains` | placement | an older host cannot report device memory or take a GPU choice | placement refusal |

The design's error table listed `host_backed_unavailable` also for a build lacking the
parking capability. The implementation reuses `capability_missing:deep_park` for that case
(review decision, 2026-09-25): it avoids a new closed code across the probe, the parser
and the protocol, at the cost of a less specific capability name in one refusal. The CLI
maps each code to an existing exit (`StructuredError::closed_code`); no exit number is
added.

## Consequences

- A discrete-GPU machine is accounted as it is: the planner, admission and the launch
  check read the same device domain, so a switch the planner accepts passes the launch
  check with the same numbers once its victims are released.
- The host-RAM tier makes a wake a host-to-device copy instead of a disk reload on discrete
  hosts, at the cost of pinned host RAM that the ledger charges and bounds.
- Every deployment carries two allocations per phase on a discrete host; explicit
  `resources:` written for one domain are refused rather than read as unlimited.
- A fresh install serves inference to the network with a random 256-bit key. An existing
  install is widened once, with a notice, a backup and a marker; narrowing it is one flag or
  one line.
- One more closed-set capability exists; an older host with a discrete GPU stays refused,
  now with a precise reason.
- With the 0.75 utilization floor and the device overhead, a vLLM deployment needs a card
  of about 10 GiB or more (an 8 GB card's managed limit is below 0.75 of the card plus the
  overhead); on a smaller card the host still boots and each vLLM deployment is refused
  `insufficient_device_memory` with its numbers. SGLang has no floor.
- CPU and Fake-engine tests pin the accounting and the configuration. They are not
  qualification: that a native engine recipe works on a discrete card is established only
  by the live rows (DG1–DG7).

## Open issues

1. Moving a running or parked instance to another GPU is out of scope; a stopped instance
   prefers its last GPU.
2. The engine host overhead (4 GiB) is a placeholder, to be replaced by the measured process
   RSS after live runs. The parked device residue (1 GiB) is measured per revision, host and
   installation since ADR 0014 amendment A13 and charged once measured, never below the
   placeholder.
3. The SGLang ModelOpt refusal for `host_backed` may be lifted after a live check, since a
   wake from the CPU backup does not reload from disk.

## Amendment A1: a 16 GB card sizes and starts a 9 GB model (2026-10-03)

Problem: found live on 2026-10-03 with FrogNano-4B-2609 (BF16, 9.32 GB of weights) on a
16 GB laptop GPU, vLLM 0.29 and SGLang 0.5.20. With no memory stated, §3 derived a
14.48 GiB charge (request plus the CUDA context charge) against the card's 14.71 GiB
managed limit, so the deploy was accepted, but the start stayed `queued` forever. The idle
card had 15.54 GiB free: 348 MiB is the driver's own reservation and 112 MiB a display
server, so the admission and launch checks, which asked for the allocation plus the whole
1.28 GiB reserve on top of what was free, could never pass. The reserve was counted twice:
it is outside every charge (the managed limit is the card minus the reserve) and the memory
it exists to absorb was also missing from the free figure. Declaring only `memory.request`
did not help: the KV cache was derived with the unified 8 GiB margin and came out negative,
and an undeclared startup peak took the unified placeholder (weights × 2.25 plus 8 GiB),
far beyond the card.

Rule:

- **The device reserve absorbs memory held outside CapyCTL.** On a `device` domain the free
  memory admission, the switch planner's observed room and the launch check require after
  the allocation is the reserve less the memory nobody accounts for (the card's capacity
  minus its free memory minus what CapyCTL's own processes were sampled holding), never
  below zero. The ledger still keeps every charge within the managed limit, so the reserve
  stays outside every charge. Memory beyond the reserve still refuses: the card must
  physically hold the allocation. The launch check has no process attribution and counts
  everything in use as unaccounted, which lowers its requirement to the physical fit only.
  Host memory (`unified` and `distinct` domains) keeps its whole reserve.
- **A request declared for a card is sized like a derived one.** When a deployment declares
  `memory.request` on a device domain without `resources:`, its margin is the weights × 0.10
  of §3 (recorded as `margin_bytes`), so a KV cache left out is the request less the
  weights × 1.10, and an undeclared `memory.startup` is the request. A revision frozen
  before this amendment records the family margin and re-resolves as it was.
- **Status shows the card's figure.** `status deployment` and `deploy` show STARTUP as the
  device charge with the host RAM beside it (`14.5 GiB (+4.0 GiB RAM)`); the JSON adds
  `startup.device_bytes` and `startup.host_bytes` beside `startup.bytes`, their sum. A start
  that waits (for memory, a measurement) shows its reason under the table, and so does a
  checkpoint the host could not measure.
- **A leased engine port must be free.** A launch whose leased loopback port another program
  listens on is refused `port_conflict` before anything starts (it was started, its
  readiness probe reached the other program, and the launch was stopped as uncertain). The
  next start leases a free port: the lease already skips a port it cannot bind.

Live (2026-10-03, the same laptop): a deployment stating only `name`, `engine` and `model`
was charged 14.48 GiB of the card and started and served FrogNano-4B-2609 on vLLM 0.30.0
(context fitted to 116160 tokens; 12.9 GiB of the card in use when ready, 60 tokens/s) and
on SGLang 0.5.21 (12.6 GiB in use); with `context_length: 16384` it did so on vLLM 0.29.0
too. With another program listening on the first port of the range, the SGLang launch
leased the next one.

### Note of 2026-10-30 on amendment A1: the startup rule without the weights (accepted 2026-11-09, #219)

Owner decision 2026-11-09: accepted as written (issue #219, PR #232), to be confirmed by a live
check on a discrete card before 0.1.11 is published.

Problem: A1's rule that an undeclared `memory.startup` beside a request declared for a card
is the request was applied only when the checkpoint's weights were known at resolution.
Acceptance resolves a declared request without them, so such a revision took the unified
placeholder: the request plus ADR 0014 amendment A8's first-start graph allowance (1.25 GiB,
doubled for a draft model), charged on the card beside the CUDA context. On a 16 GB card
(14.7 GiB managed) a 12.86 GiB request was charged 15.4 GiB at every start and never started,
since a card has no solo first start and nothing was ever measured.

Rule:

- **A1 applies whether or not the weights are known.** A request declared for a card,
  without `memory.startup` or `resources:`, has a startup peak equal to the request, on one
  GPU and on each of N GPUs of one host (ADR 0035 §3), a speculative deployment included: A8's
  graph allowance no longer applies to a request declared for a card. The first start is
  charged the Ready figure (provenance `default`) until amendment A2 measures it. A revision
  frozen with the placeholder (it records `startup_graphs_bytes`) keeps it.
- **The host charges the server's figure.** The server sends a launch on a card its startup
  figures per domain (`startup_bytes`, `startup_host_bytes`, amendment A2) for an
  unmeasured start too, whenever the host declares `startup_host_bytes`, so a host that
  resolves the estimate by the earlier rule charges what the server reserved. A host without
  the capability gets the plan it always got.
- **A start a card can never admit is shown.** `validate config --host` and `status
  deployment` name the host, the card, the startup charge and the managed limit
  (`startup.over_limit`) for the card the revision was resolved on.

CPU and Fake-engine tests only; not yet checked live.

## Amendment A2: the startup peak is measured per memory domain (owner decision 2026-10-21)

Problem: found during the discrete container qualification (2026-10-21, the 16 GB laptop
card). ADR 0014 amendment A2 measures a revision's startup peak on a first run and reserves
it for later starts, but only for a cold phase of one allocation: the measurement was the
largest drop in one domain's published availability. On a discrete GPU the cold phase
charges two domains (§3), the card and host RAM, so nothing was ever measured there, and
every start kept the estimate (`startup.provenance` `default`).

Rule:

- **Each domain is measured on its own, from the launch's own processes.** While an
  uncontended Initialize runs on a discrete GPU, the coordinator samples the host's
  processes with its availability (ADR 0007). Once the engine is ready, the samples are
  matched to the process identities it reported (as for the parked charge, ADR 0014
  amendment A13): the card's peak is the most GPU memory the driver attributed to them in
  one sample, host RAM's the most resident pages (`RssAnon` + `RssShmem`, §4). Another
  program's memory on the card or in host RAM is not counted, which an availability drop
  could not tell apart. Samples inside a reported kernel build are left out (ADR 0014
  amendment A12), and a start beside another activation on its host records nothing, as on
  unified memory.
- **Recorded per domain.** A peak is recorded per revision, host, engine installation and
  memory domain, the largest kept (store schema v52; a peak recorded before keeps the
  domain of its revision's one cold allocation). A unified pool's peak is one such record.
- **Each estimate is replaced once its domain is measured.** A later start of the revision
  on that host and installation reserves each measured domain's peak, never below that
  domain's steady charge, and the estimate on a domain not yet measured (a host whose
  reporter does not split a process's memory measures host RAM only). A declared
  `memory.startup` or a declared `resources:` block is the operator's and is never
  replaced, as before.
- **The host charges the same.** A remote host is sent both figures:
  `SingleLaunchPlan.startup_bytes` is then the card's and the new `startup_host_bytes`
  (field 18) host RAM's, and the host charges each on its own domain, never below the steady
  charge it resolves there. The field is gated by the capability `startup_host_bytes`
  (ADR 0017): a host without it is refused `host_capability_missing:startup_host_bytes` for
  such a launch before anything is sent. Any other launch carries no `startup_host_bytes`
  and needs nothing new.
- **Status says where each figure came from.** Beside `startup.device_bytes` and
  `startup.host_bytes`, `startup.device_provenance` and `startup.host_provenance` are
  `measured` or the estimate's provenance; `startup.provenance` is the card's. Each
  `startup.measured` record names its `domain`. A starting instance's `startup` carries the
  same fields.

Nothing here changes admission, the placeholders or the measurement on unified memory.
CPU and Fake-engine tests only; not yet checked live.

## Amendment of 2026-10-25: one model on several GPUs of one host (ADR 0035)

Owner decisions 2026-10-25 ([ADR 0035](0035-multi-gpu-one-host.md)).

- **§6, placement.** A deployment with `topology: {tensor_parallel: N}` and no named hosts runs
  on N identical GPUs of one host: placement evaluates (host, set of N GPUs) instead of (host,
  GPU), takes the set whose smallest headroom is largest, then the lowest indices, and pins
  the engine to the set with `CUDA_VISIBLE_DEVICES` listing the UUIDs in rank order (indices
  with `CUDA_DEVICE_ORDER=PCI_BUS_ID` when the host published no UUIDs). `devices` may pin
  exactly N GPUs; `topology: auto` lets CapyCTL choose N from the cards' managed limits.
- **§6 and §11, codes.** `multi_gpu_unsupported` is narrowed to two or more `devices` without a
  `topology` (its hint names the `topology` to add), a unified-memory host, and an engine with
  no local multi-GPU mode (TensorFold, custom engines). New: `topology_devices_mismatch`
  (exit 2), `multi_gpu_mixed_devices` (exit 5), `tensor_parallel_indivisible` (exit 5) and
  `insufficient_gpus` (exit 4).
- **§3, the budget.** Each chosen GPU's `device` domain is charged one rank; the system domain
  carries the engine overhead plus a per-rank overhead.
- **§4, residents.** The per-process reading is per process and GPU
  (`--query-compute-apps=pid,gpu_uuid,used_memory`); a process's device bytes are credited to
  the domain of the GPU they are on, so a single-GPU launch's credit no longer depends on
  which GPU a stray context lands on. A row naming a UUID outside the inventory refuses the
  whole sample.
- **Amendment A2, peaks.** The startup peak of a launch on N GPUs is the largest any chosen
  GPU showed, stored per revision, host, installation and N, and applied to every GPU of a
  later start at that N; a record from before ADR 0035 is the N = 1 record.

## Amendment of 2026-10-30: a declared vLLM request is rendered as its own share (accepted 2026-11-09, #225)

Owner decision 2026-11-09: accepted as written (issue #225, PR #233); the 0.75 floor for a
request CapyCTL derives stays until a live test on a 16 GB card shows whether it can go.

Problem: found on a 96 GB RTX PRO 6000 with vLLM 0.32.0. §3's 0.75 floor was applied twice:
to a request CapyCTL derives, and to the `--gpu-memory-utilization` §4 renders from any
request. A deployment that declared `engine_config.memory.request` was charged that request,
but vLLM was still told 0.75 of the card, and vLLM checks at start that its share of the card
is free; a declared request below 0.75 could not start beside a model holding more than a
quarter of the card. The floor does not size the KV cache (every launch passes
`--kv-cache-memory-bytes`); it guards the start failure §3 records for vLLM 0.29, whose cause
was not recorded.

Rule:

- **§3 and §4, the floor.** The 0.75 lower bound applies only to a request CapyCTL derives
  (and to the standalone template, which states a derived request). Such a request is at
  least 0.75 of the card and is rendered as its share, rounded up to a whole percent, at
  least 0.75 and at most 0.99, as before.
- **§4, a declared request.** A declared `memory.request` is rendered as its own share of the
  card, rounded up to a whole percent, at most 0.99, with no lower bound beyond 0.01.
  Admission is unchanged: a declared request was already charged as declared.
- **Upgrade.** A revision already accepted with a declared request below 0.75 of its card is
  told that smaller share at its next start; a model that needs more fails to start
  (`launch_failed`) and its request has to be raised.

Unified-memory hosts are unchanged. CPU and Fake-engine tests only; not yet checked live.

## Amendment of 2026-11-09: remove the derived vLLM floor for 0.2.0 (#225)

Owner decision 2026-11-09 supersedes the derived-request floor retained by the
2026-10-30 amendment. **Pending live confirmation on vLLM 0.32.0 and 0.33.0.**

- **§3, derivation.** A vLLM request on a discrete GPU follows the same
  `weights × 1.10 + kv_cache` rule as SGLang, without a minimum fraction of the
  card. Standalone's generated request follows the same rule. The CUDA-context
  charge, managed-limit admission and explicit KV bytes remain unchanged.
- **§4, engine sizing.** Both derived and declared requests render their own
  share of the observed card, rounded upward to ten-billionths, between 0.01
  and 0.99. This keeps the precision fix of PR #245 inside the charged footprint.
- **Upgrade.** Frozen revisions retain the memory request they were accepted
  with. Deploy a new revision to derive the smaller request. Unified-memory
  hosts keep their low fixed utilization gate and unchanged sizing.
- **Remote launch.** The plan carries a default-false
  `vllm_device_request_no_floor` bit. True requires the identically named
  host capability; absence preserves the legacy derivation on an upgraded
  host. Snapshot decoding and checkpoint refresh retain the same rule.

The historical vLLM 0.29 start failure on a 16 GB card remains unexplained.
CPU and Fake-engine tests are not qualification; live launches on vLLM 0.32.0
and 0.33.0 and a discrete-card co-residence check are still owed.

## Amendment of 2026-11-30: first-start host RAM (0.2.0, #244)

The owner extends ADR 0015's solo first start to the system domain of a
discrete host. The earlier flat cold host charge missed eager loading:
a reported vLLM 0.32.0 load of an 18.8 GB checkpoint held
28,262,187,008 bytes (26.3 GiB) of anonymous/shared host RAM while charged
4 GiB under a 16 GiB system limit. The reporter's later measurements show
that loader and shard size, not a quantization label alone, explain the peak.

For derived, unmeasured startup budgets, only the cold system allocation
changes. Let H be 4 GiB plus 3 GiB per additional rank, W the whole
checkpoint's known weight bytes, and N the number of local workers:

| Loader | Host placeholder, before the existing steady floor |
|---|---|
| vLLM actually rendering `safetensors_load_strategy: eager` | H + N × min(W × 3.6, W + 32 GiB) |
| vLLM lazy or no rendered loader choice; SGLang | H + N × W × 2.25 |
| llama.cpp with mmap | existing host floor |
| llama.cpp without mmap; TensorRT-LLM | H + N × W × 2.25 |

llama.cpp splits layers in one process, so N is one there. vLLM TP workers
can each read the same checkpoint shards before selecting their tensor
slice: do not divide their host loading estimate by the number of cards.
Unknown weights keep the floor in a configuration preview, but a loader
that needs weights cannot start until the stat walk sizes them. The
`checkpoint_digest_pending` refusal ends when those bytes arrive; a pending
full hash does not block the now-sized first start. A declared card request
must not bypass this and freeze a flat host budget.
llama.cpp's `no_mmap` takes the conservative path. A custom engine's explicit
resources are unchanged.

These are placeholders, not newly measured per-engine or per-format ratios.
The eager expression reuses ADR 0014 A21/A22's conservative loader rule;
the other conservative expression reuses A8. The vLLM adapter renders eager
only where `renders_eager_loader` says it does; non-parking defaults remain
unrendered. vLLM lazy and SGLang's safetensors iterator map files and stream
tensors rather than keeping every file as anonymous host memory. However,
the automatic Python loaders can also deserialize PyTorch checkpoints:
the agent accepts `.bin`, `.pt` and `.pth`, and effective checkpoint facts
do not prove a safetensors-only loader. Thus their first-start bound remains
conservative, not a claim that every model keeps a full host copy. This lets
small mapped models start solo when the conservative estimate is too large,
then use their smaller measured peak. No new unmeasured format ratios are set.

llama.cpp's GGUF loader has mmap on by default in the adapter, so its
file-backed path keeps the existing floor; disabling mmap takes the
conservative bound in one loading process. TensorRT-LLM has no qualified
discrete host-loading bound. TensorFold requires explicit `resources` and
keeps that declared host budget; no first-start placeholder is derived.
Upstream reference: [SGLang's iterator](https://github.com/sgl-project/sglang/blob/v0.5.22/python/sglang/srt/model_loader/weight_utils.py).

Take the maximum of this estimate and the existing steady system charge.
Do not add a `host_backed` CPU backup again: that copy is already charged
in every phase. Ready, parking, parked and wake keep their previous charges;
deep parking does not retain a cold loading transient.
An ordinary declared `memory.startup`, or explicit `resources`, keeps its
existing contract. A25's declared fixed-share peak describes the card only:
host RAM retains its independent estimate and later measured peak, without
changing the card's declared peak. The system domain alone may use the solo
reservation; fixed-share overrun checks still apply before Ready.

If an unmeasured host estimate exceeds the system managed limit while its
steady charge fits, the first start reserves the whole system limit and
runs with no other charged engine on the host, including on other cards.
The card allocations must still fit their own limits; they are never clamped.
The existing fresh-observation and full host free-reserve checks remain.
This is controlled measurement under a reservation, not an OS memory cap or
a guarantee that an estimated peak fits: as on unified memory the actual
first peak can exceed the reservation. A measured or declared charge above
the whole limit is refused with both numbers and the setting to raise (#242).

For the reported weights the eager placeholder is 57,454,705,664 bytes
(53.5 GiB), rather than 4 GiB. With a 16 GiB system limit the first start
therefore runs alone, charged 16 GiB until Ready. After the reported peak is
recorded, a later start still needs 26.3 GiB and is refused until the system
managed limit is raised. No measured peak is reduced to make it fit.

On upgrade, old normalized snapshots still decode exactly. A new start
refreshes only an unmeasured system placeholder, including a pending
checkpoint's sized weights. Existing in-flight plans and measurements keep
their bytes and evidence identity. New resolutions record a derivation marker
only when their cold host charge actually increases; unchanged loaders,
unified deployments and declared ordinary budgets keep their fingerprints.
CPU and Fake-engine T54 tests are not native qualification. Check first
start, stop, measured restart, solo exclusion and explicit-loader behavior on
a discrete-GPU laptop before claiming qualification.
