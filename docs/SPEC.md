# Keystone — Architecture and Implementation Handoff

**Revision:** 0.2  
**Date:** September 10, 2026  
**Owner:** Eduardo Rodrigues Dias  
**Status:** Consolidated design for implementation planning. No Keystone runtime has been implemented or qualified by this document.  
**Supersedes:** `keystone-initial-design.md`, revision 0.1, and conflicting configuration/CLI sketches in the preceding discussion.  
**Engine delivery order:** vLLM first; SGLang immediately next.

> One endpoint. Bring your own inference engines. Explicit deployment ownership, safe model residency transitions, and aggregate resource control.

## How to use this specification

Read sections 1–5 for the product boundary, sections 6–13 for behavior and safety, and sections 14–19 for interfaces, configuration, and delivery. Section 20 defines acceptance tests. `AGENTS.md` is the companion working agreement for contributors; this document is authoritative when summaries differ.

**MUST / MUST NOT** identify required behavior. **SHOULD** identifies a recommended default that may be changed with a documented architectural decision. Implementation language, internal libraries, numeric default tuning, and the illustrative YAML field names are baseline proposals, not claims of separately approved implementation details. The requirements and ownership boundaries are the established direction.

All Keystone commands, protocol names, and YAML below describe a proposed product. They are not available commands or tested engine recipes. Sources establish specific upstream behavior only. A source-backed engine capability does not establish that a particular patched build, checkpoint, cache layout, or multi-node combination works.

## Navigation

| Area | Sections |
|---|---|
| Product and deployment model | [Scope](#1-purpose-and-agreed-scope), [objects](#2-vocabulary-and-durable-objects), [roles](#3-roles-process-boundaries-and-packaging), [enrollment](#4-enrollment-and-host-preparation), [ownership](#5-managed-deployments-attachment-and-adoption) |
| Runtime behavior | [Lifecycle](#6-deployment-lifecycle-and-durable-intent), [resources](#7-resource-contracts-and-aggregate-boundaries), [profiles](#8-runtime-profiles-and-the-enginelauncher-contract), [adapters](#9-engine-specific-integration-boundaries), [routing](#10-routing-waiting-draining-and-fairness) |
| Distribution and reliability | [Multi-node](#11-multi-node-groups-and-failure-coordination), [KV caches](#12-kv-cache-integration-and-data-lifetime), [protocol/recovery](#13-control-protocol-supervision-and-recovery) |
| Handoff | [CLI](#14-action-first-cli-and-interfaces), [defaults](#15-configuration-model-and-generated-defaults), [YAML](#16-illustrative-configuration-examples), [metrics](#17-observability-and-benchmark-evidence), [delivery](#18-delivery-sequence-and-module-boundaries), [decisions](#19-decision-register-and-review-gates), [tests](#20-acceptance-test-matrix), [sources](#21-revision-history-and-source-boundary) |

## 1. Purpose and agreed scope

Keystone makes a catalog of model deployments available on hardware that cannot keep all model weights resident simultaneously. A client chooses a public model ID. Keystone admits the request, activates the corresponding deployment when necessary, and routes inference to its engine group. Activation may restore a parked group or start a stopped one.

The project is a fresh, standalone open-source controller, not a fork of an existing proxy or a modification embedded inside an inference engine. Its value is correct lifecycle and residency management, not an assertion that no other project supports routing, unloading, or sleep helpers.

### 1.1 Established requirements

| ID | Requirement |
|---|---|
| R01 | Built-in engine families: vLLM, SGLang, TensorFold (ADR 0023) and llama.cpp (ADR 0029). Custom engines use the manifest contract (ADR 0031). |
| R02 | One platform-appropriate executable supplies the client CLI, server, host-agent, and standalone roles. |
| R03 | External stock or patched engines remain independent: native installations, virtual environments, approved scripts, and later supported container/service launchers. |
| R04 | Support colocated operation and a server on a different machine from the engines. |
| R05 | Use a lifecycle agent on every directly managed host; enable inference ingress only on API-facing members of an engine group. |
| R06 | Deploy a model as a deployment of one or more instances, placed by the scheduler from live capacity on an explicit allowed host set or selector, or pinned to one host, without manually launching any engine (ADR 0013). |
| R07 | Distinguish attachment to an existing service from ownership of its lifecycle. |
| R08 | Keep initialized engines parked where the declared residency tier can be delivered (ADR 0010, ADR 0011); otherwise use stop/start. |
| R09 | Keep model parking and KV-cache offloading separate but coordinate their resource ownership and compatibility. |
| R10 | Deployments request resources and select cache integrations; hosts enforce aggregate boundaries across all managed owners. |
| R11 | Use action-first commands: `keystone <action> <resource>`. |
| R12 | `deploy` without `--wait` returns a durable deployment ID; status remains queryable after the CLI disconnects. |
| R13 | Generate safe default configuration when no implicit configuration exists; never replace an explicitly supplied missing or invalid file with defaults. |
| R14 | Preserve streaming, cancellation, fairness, whole-group ownership, and recovery correctness through every lifecycle transition. |

### 1.2 Boundaries and non-goals

Keystone owns routing, admission, deployment intent, reservations, lifecycle coordination, local supervision, and operational visibility. Engines own tokenization, kernels, batching, attention, tensor/pipeline distribution, and inference. Cache backends own KV serialization and block management.

The initial product does not install drivers, compile kernels, quantize checkpoints, download checkpoints implicitly ([ADR 0008](design/adr/0008-engine-installations-and-runtime-types.md) permits materializing an explicitly declared model source), implement tensor transport, build a new KV storage format, or provide cloud placement, billing, training, a desktop marketplace, or high-availability consensus. Other tools may call Keystone, but none is required to operate it. Ray and container runtimes are not mandatory Keystone dependencies; an explicitly selected engine recipe or launcher may have its own requirements.

> **Amended by [ADR 0044](design/adr/0044-engine-installation.md)** (owner decisions 2026-11-30; 0.3.0).

The kernel-compilation exclusion has one narrow exception: an owner may explicitly select and confirm user-local installation of an engine and building that engine's kernels, including cold-start JIT. This does not authorize driver, system-package or CUDA-toolkit installation, privilege elevation, implicit engine installation, automatic upgrades or checkpoint quantization. Installation, registration-and-approval, and deployment remain separate actions (ADR 0044).

Stopping installation inspection sends no build-cancel request and retains
unsettled charges. Stopping the host or standalone process can interrupt its
local build; restart reconciles the retained charge. Role shutdown cancels
coordinator-lock waiters, but joins ledger transactions that have begun before
coordinator teardown and release of controller ownership.

llama-swap and NVIDIA PAIR are reference projects, not dependencies or the implementation base. Do not position Keystone merely as the first router with unloading or sleep. Any later integration must establish one lifecycle owner rather than letting two controllers manage the same engine.

Do not turn one initialized base-model engine into an arbitrary different architecture by swapping a model name. Separate runtime configurations are separate deployments. Adapter-specific LoRA support or compatible weight-update use cases are later features, not a substitute for this ownership model.

## 2. Vocabulary and durable objects

> **Amended by [ADR 0008](design/adr/0008-engine-installations-and-runtime-types.md).**
> Engine family, engine installation, runtime type and model source are the terms of
> record. "Runtime profile" below is the same object as an engine installation.
> "Model recipe" narrows to an internal frozen artifact derived from a deployment.

| Object | Meaning and identity |
|---|---|
| **Server** | Integrated controller, scheduler, management API, and inference router. One active controller in the initial scope. |
| **Host / agent** | User-facing resource `host`; agent is the local process implementing its control contract. Host identity survives reconnects and is not its display name or IP. |
| **Runtime profile** | Host-approved adapter, executable/launcher, environment, build fingerprint, and control constraints. Multiple profiles of the same engine may coexist. |
| **Model recipe** | Checkpoint identity, engine tuning, topology, resource estimates, and lifecycle/cache requirements reusable across deployments. |
| **Deployment** | Durable named declaration of model, engine installation and configuration, instance count, placement constraints, route and policy. Its deployment ID survives start, park, stop, count changes and controller restarts. |
| **Instance** | One engine group realizing a deployment, with its own generation, runtime binding, reservation, lifecycle and placement. A deployment declares its instance count; instances share its model, engine configuration, route and policy and differ only in placement and runtime identity (ADR 0013). |
| **Engine group** | The complete runtime realization of one instance, potentially multiple processes and hosts. |
| **Member / worker** | Host-local processes participating in the group; head and worker are assignment roles, not permanent host types. |
| **Resource domain** | A physically meaningful accounting unit: unified/system RAM, discrete device memory, filesystem capacity, or remote storage capacity. |
| **Exclusive pool** | The set of devices a group reserves exclusively while ready or activating, with shared host budgets checked separately. Overlapping sets conflict. |
| **Resource owner** | Unique account for a deployment allocation, retained private cache, or shared service. Physical allocations are charged once. |
| **Cache profile/service** | An engine integration plus private allocations, or an independently owned shared service and client quotas. |
| **Operation** | A durable lifecycle attempt for a deployment. Internal operation IDs support history and deduplication; normal users can work with the deployment ID. |
| **Generation** | Monotonic per-deployment identity; each instance activation draws a new value, so deployment and generation identify one instance incarnation. Used to reject stale commands and inference dispatch. Not evidence that an old process stopped. |

Separate administrative intent from observed state. A stopped deployment may be enabled for on-demand activation or explicitly suspended. Those are not the same condition.

## 3. Roles, process boundaries, and packaging

### 3.1 Responsibilities

| Component | Authority |
|---|---|
| Controller | Desired deployment state, activation decisions, group transitions, retries, ownership reconciliation. |
| Scheduler | Exclusive device ownership, aggregate budget reservations, queues, fairness, and reclaim decisions. |
| Router | Public model resolution, admission, waiting requests, backend dispatch, streaming and cancellation accounting. |
| Host agent | Approved launches, local worker identity, memory/storage observations, local safety checks, and adapter execution. |
| Engine adapter | Engine-specific inspection, readiness, quiescence, park/restore, and optional cancellation/cache barriers. |
| Launcher | Start and stop semantics for an owned process tree, container, or service. Independent of the engine adapter. |
| Host inference ingress | Narrow authenticated forwarding to the assigned engine; no independent model selection or global scheduling. |

The controller decides what should run. The agent may reject an unsafe or unauthorized transition. It MUST NOT independently evict another model or restart a distributed rank contrary to group policy.

### 3.2 Deployment modes

**Standalone:** `keystone start standalone` runs the server and embedded host-agent components together. Use the same contracts and domain model, with in-process calls rather than enrollment and a network management stream. A separate local proxy hop is unnecessary if equivalent admission and endpoint isolation are preserved.

**Remote:** `keystone start server` runs the server; `keystone start host` runs one agent per managed host. The server may be GPU-less. An agent establishes an authenticated connection to the server and controls engines locally.

**Mixed:** the server may manage an embedded local host plus remote hosts. Client-only machines need the executable and credentials, not a running agent.

*Amended 2026-12-02 (owner decision, issue #302):* Each new SGLang launch,
including one from a kept deployment, MUST freeze the affected host's current
boot inventory publication rather than the digest in the revision's effective
snapshot. That snapshot remains historical evidence of acceptance. Collection
is synchronous before the coordinator starts. If the role publishes no inventory,
the launch MUST carry no digest and the existing native gate MUST refuse it;
Start acceptance, wake scheduling and group preflight are unchanged. Collection
failure MUST emit one boot-time role warning with a closed reason class; a host
with no NVIDIA devices, a supported shape, gets a notice instead.
An explicit operator `device_inventory_digest` pin remains a constraint and MUST
match fresh inventory.

On the embedded host, a NEW launch's selected device UUIDs MUST agree between
the accepted revision and the current publication when one exists. A missing
selected device, a changed UUID at its domain key, or a selected device this
boot could not corroborate MUST fail spec construction
with `placement_inventory_changed`, as an ordinary launch failure, not a new
Start response. The refusal is terminal for the role's lifetime: the start
gives up after one attempt instead of retrying on its cooldowns. The historical device mapping is not overlaid or automatically
remapped. Enrolled hosts resolve against their own current approved document;
this amendment adds no accepted-to-current device UUID comparison there.
Placement does not avoid a card whose identity changed, so an unpinned
deployment placed on such a card fails with `placement_inventory_changed`
although another card would work.

Retained reconstruction MUST overlay the current boot digest, or no digest when
publication is absent, without changing the historical snapshot. Observation,
Stop and verified cleanup remain available. A restart-parked deployment can
relaunch on wake (ADR 0033 §7); its reconstructed launch MUST retain the same
device-domain sizing as a new launch and pass the existing fresh native gate.

```text
Management: CLI -> server -> host-agent control contract -> engine/launcher
Inference:  client -> server router -> API-head ingress -> engine
Storage:    engine/cache connector <-> configured checkpoint or KV storage
Compute:    engine ranks <-> engine ranks, using the engine's own transport
```

Management RPCs MUST NOT become an implicit tunnel for prompts, token streams, weights, or KV payloads. Outbound agent connectivity does not establish router-to-ingress or engine-peer reachability; preflight those paths separately.

### 3.3 Implementation baseline

Recommend Rust throughout the long-lived Keystone components, with one executable per supported OS/architecture. This favors distribution and separation from engine environments; no unmeasured speedup over Python is asserted. Keep Python available for external launch helpers and integration tests, not as a required server runtime.

Recommended baseline: asynchronous I/O, a transactional embedded server store and local agent journal, and versioned gRPC with mutual TLS for remote control. SQLite is a reasonable initial store candidate. Record the language, storage, and transport decisions before scaffolding; do not introduce a second language/runtime or external broker without a specific justification.

Linux ARM64 and x86-64 are first validation targets. macOS roles and compatible Metal-backed engines require their own tests. A single binary is not one universal binary or a promise that no system libraries are used. Engine dependencies remain external. GPU telemetry support MUST be optional on server-only machines.

## 4. Enrollment and host preparation

### 4.1 Workflow

1. Initialize/start the server with an empty inventory.
2. An authenticated administrator creates a short-lived, single-use host invitation.
3. On the compute host, `join host` verifies server identity and enrolls using that invitation.
4. The host generates and retains its private key locally; issued credentials are scoped to its host identity.
5. `start host` connects using the saved identity, reports inventory and approved runtime profiles, and begins reconciliation.
6. The operator validates local preparations, then deploys models through the control-plane API.

The invitation carries the server address, trust pin or CA material, and bootstrap credential. Enrollment has a narrowly scoped server-authenticated bootstrap endpoint because a new host does not yet possess a client certificate. It MUST NOT bypass trust verification, use insecure TLS as a convenience, or require giving the host a general administrator token.

A valid invitation can preauthorize enrollment. Optional pending approval is a policy, not an additional mandatory manual host-inventory entry. Reusing or replaying an invitation is rejected, with idempotent recovery for the same enrollment transaction where securely identifiable. Secrets are not printed in normal logs or kept in role YAML.

Host-name collisions do not authorize replacing an existing identity. Certificates must be renewable and revocable; a revoked host must not continue accepting new commands through an old connection. Losing identity files requires explicit recovery/re-enrollment, not automatic adoption of a similarly named host.

> **Amended by [ADR 0016](design/adr/0016-revoked-host-recovery.md)** (owner decision 2026-09-24).

A revoked host, or one that lost its identity files, recovers by re-enrolling under its **same** host identity, never under a new one and never by adopting a name. An authenticated administrator issues an explicit recovery invitation for the revoked host (`invite host <name|id> --recover`); it is single-use, short-lived, bound to that host id and journaled, and it is refused for a host that is not revoked. The host redeems it explicitly (`join host --recover`), keeping its state and journal, or starting from fresh identity files if they were lost, and always with a new key. It receives a new certificate bound to the same host id. Revocation is per certificate: the old certificate stays revoked for ever. Name-collision rules for new hosts are unchanged. On reconnect the host is reconciled as after any session loss (§13.2): a Ready engine it still owns is re-proven by a fresh probe against its recorded process identities before dispatch reopens; anything unproven stays closed and charged; pending stops and drains complete through the ordinary path. A host whose journal was lost cannot re-prove its engines: they stay uncertain and charged until an operator stop settles them on gone evidence, which the host reports by observing the server's recorded process identities without signalling anything it does not own. Accounting is never released without evidence.

### 4.2 Preparation is not deployment

A host may enroll before engines or checkpoints are installed. Track independently: enrolled identity, current connectivity, profile eligibility, and deployment readiness. Online does not mean eligible for every recipe.

Host administrators register trusted runtime profiles, permitted devices and directories. The initial release does not silently install engines, execute discovered scripts, or download weights. `doctor host` performs approved non-destructive checks; destructive park/restore verification is an explicit operation.

> **Amended by [ADR 0018](design/adr/0018-engine-registration.md)** (owner decision 2026-09-25).

Host administrators register runtime profiles with `keystone engine detect`, `add`, `list` and `remove`, the same on a host and in standalone. Registered profiles live in `engines.yaml` beside the role's configuration file and are merged with it at load; Keystone never rewrites the role document. Detection reads package metadata only and executes nothing; an installation is executed (bounded version check, installation fingerprint, deep-park probe) only after the operator names or picks it. A registered profile is published on the live control session without restarting the role (capability `live_profile_update`); the server validates it like a startup publication and keeps the previous approved snapshot when it refuses one. A published profile is removed only after the server confirms, in two phases, that no deployment on that host uses it, stopping them through the ordinary stop path when asked and never confirming without stop evidence. A deploy naming a profile no allowed host publishes is refused at once (`profile_not_published`). Keystone still installs no engine. *Amended 2026-10-01 (owner decision):* a host or standalone role starts with no engine profile. It publishes an empty profile list, keeps its deployments, places none until a profile exists, and its start banner and `keystone status deployment <name>` name `keystone engine add`. `engine remove` may remove the last registered profile through the same retirement.

> **Amended by [ADR 0044](design/adr/0044-engine-installation.md) §§1–5** (owner decisions 2026-11-30).

Engine installation, registration-and-approval, and deployment are three separately confirmed operations. An installed engine is not registered, approved, qualified or ready. Future install jobs write durable receipts beneath an owner-protected user-local root; explicit `engine add` retains its existing measurement, probe, approval and publication path and attaches receipt provenance without replacing the measured fingerprint. Manual registration and drift policy remain unchanged. `engine remove` retires profiles only; future `engine uninstall INSTALL_ID` deletes only receipt-owned bytes and refuses registered, active, uncertain or retained deployment uses. Neither operation deletes manual installations, model checkpoints or shared caches.

The agent initiates its management connection; the server sends commands over that session. gRPC supports bidirectional streaming and TLS client authentication as protocol building blocks [S8, S9]. Retry with backoff; reconnect after reboot without creating another host record. First-time setup is server-first, but steady-state boot order is not constrained.

### 4.3 Foreground roles and service operation

Role-start commands stay in the foreground. Provide normal OS service definitions rather than custom daemonization. Server and agent shutdown modes must distinguish ordinary service restart from explicit draining/termination of deployments. A role restart must not silently delete deployments. Reconciliation after restart is required even if an OS service manager also supervises the agent.

## 5. Managed deployments, attachment, and adoption

### 5.1 Managed

The agent launches an approved runtime profile and obtains a verifiable ownership handle. Keystone may drain, park, restore, stop, and recover that group under policy. Engine workers and explicitly managed cache services have separate ownership records when their lifetimes differ.

### 5.2 Attached

Attachment registers and validates an already-running inference service for routing and observation. It grants no implicit permission to sleep, kill, replace weights, restart, or evict resources. An upstream disappearing is not proof that its allocations disappeared.

If the service shares a managed host, its resource usage must be represented conservatively. Uncertain attached usage cannot be treated as reclaimable capacity. Direct external clients may bypass Keystone's in-flight counts; no drain-based lifecycle operation is authorized without exclusive admission control or a validated external quiescence contract.

An externally managed endpoint may use no Keystone agent, but restart guarantees are unavailable unless an equivalent supervisor integration is explicitly configured. Mark that limitation in status.

### 5.3 Adoption

Adoption is a separate authorized transfer of ownership, not an attachment flag that guesses a PID. Require complete worker/service identity, launch recipe, checkpoint/build identity, resource allocation, existing-supervisor handoff, and admission authority. The initial safe path is controlled drain and recreation under an agent. Do not steal ownership from another supervisor.

## 6. Deployment lifecycle and durable intent

### 6.1 Runtime states

| State | Meaning | Admission |
|---|---|---|
| STOPPED | No owned engine workers remain; cache/storage allocations may still exist. | Queue only if enabled/on-demand. |
| STARTING | Cold initialization is in progress and resources are reserved. | Queue. |
| READY | Whole-group model readiness and allocation checks pass. | Admit within limits. |
| DRAINING | New admission is closed; accepted work is completing. | Queue. |
| PARKING | Selected release protocol is running. | Queue. |
| PARKED | Initialized runtime retained; release conditions verified; residual budgets retained. | Queue/restore if enabled. |
| WAKING | Allocations and model contents are being restored. | Queue. |
| STOPPING | Owned engine workers are being terminated and accounted for. | Queue or reject according to desired state. |
| RECONCILING | Ownership, generation, runtime state, or resources are being established. | Closed. |
| FAILED | Recovery required; resources may still be occupied. | Closed except bounded recovery wait. |

`FAILED`, loss of connectivity, or expiration of a command lease MUST NOT release a resource reservation without evidence. Liveness of an HTTP server is not model readiness.

> **Amended by [ADR 0030](design/adr/0030-decision-models.md)** (owner decisions 2026-10-17).

A model that generates no text (a deployment with `api: decisions`) is ready when it answers one fixed decision completely and well-formed, where a chat model would generate text: one `POST /v1/systemone` request with a short text state and one `choice` question of three options, one of which the state names, answered with a probability for every option and no other, each finite and between 0 and 1, summing to 1 within 1e-3, and a pick that is one of the options. It need not pick the named option. This holds at start, after a wake, and when a host or a restarted standalone role re-proves a retained launch; `/health` and `/v1/models` alone are never its readiness, and it is never sent a chat probe in place of the decision. Its wake check records the first such answer, with the probe's version and the comparison rule, for the launch (deployment, instance, generation and launch incarnation) and passes a later answer only when it picks the same option with every probability within 0.05 of the reference; a reference of another kind or probe version is never compared with it. A decisions deployment resolves `restart_only` and never parks, so no transition compares today: each restart is a new launch that records its own reference.

> **Amended by [ADR 0036](design/adr/0036-embeddings.md)** (owner decisions 2026-10-27).

A model that answers with a vector (a deployment with `api: embeddings`) is ready when it answers one fixed embedding request completely and well-formed: version 1 of the probe of kind `embedding`, one `POST /v1/embeddings` request with one fixed text input and `encoding_format` `float`, sent to the launch's own loopback endpoint with its own key, never through ingress or the router, answered with exactly one `data` entry of `index` 0 whose `embedding` holds at least one number, every number finite, with a finite Euclidean norm above 1e-6. The vector need not be normalized. The answer's length is recorded as the instance's native dimension. This holds at start, after a restart, after a wake, and when a host or a restarted standalone role re-proves a retained launch; `/health` and `/v1/models` alone are never its readiness, and it is never sent a chat probe in place of the embedding. Its canary records the first ready answer as the reference (the dimension and the vector, as little-endian float32, with the kind, version and tolerance); a later check passes when the dimension is the same and the relative distance `‖v − r‖ / ‖r‖` is at most the tolerance, and otherwise fails `wake_mismatch` and the instance is stopped. The check runs after every wake of a parked deployment, before the woken instance takes a request, and after every restart of a deployment that has a reference. The tolerance is provisionally 0.02; live row EM3 sets it from its largest measured distance plus a stated margin, checked against 0.02. A reference recorded by another kind or version is never compared.

> **Amended by [ADR 0041](design/adr/0041-extraction-models.md) §§4–5** (owner decisions 2026-11-04).

An extraction deployment (`api: extractions`) proves readiness with version 1 of the `extraction` probe: one fixed `POST /v1/systemone` request with one field of each type its manifest declares, sent to the launch's own loopback endpoint with its own key, never through ingress or the router. ADR 0041 §4 specifies the exact request and well-formed answers. The `answers` object must have exactly the requested names and matching types; readiness proves shape, not correctness, and null scalar values are allowed. This holds at start, after restart and when re-proving a launch after reconnect; `/health` and `/v1/models` alone are not readiness. Custom readiness checks the port, then the manifest's health path, then this request.

The first answer is the launch's wake reference, recorded with probe kind, version and declared types; references of different versions or type sets are never compared. The wake check follows ADR 0041 §5: scalar guesses match (text spans too; numbers within `1e-9` relative), without comparing whether scalar `value` is null; lists have the same ordered items and spans or are null in both; estimates and each forecast step in every form the reference has keep `value`, `median`, `p10` and `p90` within one probe step (1); every probability stays within 0.05, and being present in only one answer fails. All tolerances are inclusive. Otherwise `wake_mismatch` stops the instance. With restart-only residency and no LMCache, every restart records a new reference. Readiness accepts null lists in the engine's order, time zone suffixes, durations with no fractional part, and either published forecast form (arrays or `steps` objects), with every form present well-formed, as ADR 0041 §4 specifies.

Normal transitions:

```text
STOPPED -> STARTING -> READY
READY -> DRAINING -> PARKING -> PARKED
PARKED -> WAKING -> READY
READY -> DRAINING -> STOPPING -> STOPPED
PARKED -> STOPPING -> STOPPED
Any uncertain state -> RECONCILING -> verified state or FAILED
```

### 6.2 Residency policies

**Deep park:** preserve initialized engine state while releasing inactive weight contents; restore from the checkpoint. This is not process hibernation and does not create a model snapshot on disk.

**Host-backed park:** retain a weight backup in host RAM. Optional later policy with explicit accounting; never silently substituted for deep parking.

**Restart-only:** stop and initialize again. This is first-class supported behavior, including backends without a verified memory-release API.

A deployment declares exactly one residency — `restart_only`, `host_backed`, or `deep` — and there is no runtime ladder between them: the deployment states the tier it wants, and resolution either confirms the profile and host can deliver it or fails closed. `auto`, which formerly selected a tier at run time, is withdrawn (ADR 0010): a running SGLang engine cannot switch tiers, since its park flags are startup-only, and on the hardware in hand the choice is forced by the host's declared memory topology before launch anyway, so a runtime ladder would have nothing to choose between. `deep_required` is likewise withdrawn, because a declared `deep` residency already fails validation when deep parking is unavailable, by construction. `restart_only` prohibits sleep calls. Live verification of a tier does not override an operator's security restrictions. `host_backed` is refused at configuration time, not at first park, on a host domain declared to have device and host memory as one physical pool, since retaining a weight backup there would free nothing.

> **Amended by [ADR 0019](design/adr/0019-discrete-gpu-and-network-endpoint.md)** (owner decision 2026-09-25).

`host_backed` is supported on hosts whose device memory is distinct from host RAM; it is the default there. A deployment that states no residency gets `host_backed` on a discrete-GPU host when its weights copy plus the engine's host overhead fits the system domain's parked room, `deep` when it does not or while the weights are unknown, `deep` on a unified host, and `restart_only` when its profile opted out of deep parking or on TensorFold. SGLang with speculative decoding parks `deep` with its weights resident: the park releases the KV cache alone and the wake reloads nothing, because SGLang's weight release and disk reload would take the draft model's weights with the target's (ADR 0014 amendments A15 and A17; such a deployment that states `host_backed` is refused when it is resolved). The copy is charged on the system domain and bounded by its `parked_limit`; a switch victim whose copy would not fit is stopped, never parked `deep` in its place. A `host_backed` launch on a build without parking support is refused `capability_missing:deep_park`.

> **Amended by [ADR 0036](design/adr/0036-embeddings.md)** (owner decision 2026-10-27, question 2).

An embeddings deployment (`api: embeddings`) on vLLM or SGLang that states no residency resolves `deep` while its profile permits deep parking, on a discrete host too, and restarts otherwise; `host_backed` is refused. It parks with the calls and protections a chat deployment's `deep` park uses, and the canary of §6.1 runs after every wake. Live row EM9 qualifies this per engine; if it fails on an engine, that engine's embeddings deployments resolve `restart_only` and a stated `deep` is refused `capability_missing:deep_park`. On llama.cpp and on custom engines an embeddings deployment is `restart_only`, and `deep` or `host_backed` is refused.

> **Amended by ADR 0014 amendment A26 (#262).** Inkling2 loop checkpoints
> use `restart_only` until lifecycle is measured. An omitted residency
> selects it where checkpoint identity is available; an explicit parking
> tier refuses, including resident-weight parking. The launching host
> enforces the same refusal after deferred checkpoint inspection.

### 6.3 Command semantics

| Action | Required semantics |
|---|---|
| deploy model | Create a durable deployment. Default activation follows policy; `--activate` requests an initial activation. Updating an existing deployment requires an explicit revision-aware operation. |
| start deployment | Enable it and request one transition to READY. Restore if parked, initialize if stopped. Not a permanent pin against future swaps. |
| preinitialize deployment | Sequentially start, validate, and park; park at the declared tier (ADR 0010). Never evict live user work just to preinitialize. |
| park deployment | Drain and park at the declared tier. Leave eligible for later on-demand activation; fail clearly if explicit parking is unsupported. |
| stop deployment | Immediately set desired state to STOPPED and suspend automatic activation, drain accepted work when present, and terminate owned engine workers. During initialization, terminate the owned process group as soon as its recorded identity can be verified, without waiting for model readiness. Preserve deployment identity and configured persistent storage. |
| delete deployment | Remove route and deployment after authorized cleanup. Refuse while any instance still holds a runtime, reservation, lease, or open operation. `--stop` first stops every instance, waits for verified cleanup, then deletes; when cleanup cannot be proven yet it reports the operation as pending, leaves the deployment intact, and resumes on a retry with the same request identity. Do not delete user-owned checkpoints or cache files implicitly. The name becomes free for a new deployment with a new ID. (Owner decision 2026-09-23 replaced `undeploy model`.) |
| attach model | Register an existing service under attached ownership semantics. |

Automatic idle stop differs from administrative stop: idle eviction leaves the deployment eligible for on-demand activation. Required explicit stop behavior MUST NOT be undone by the next inference request.

An administrative stop accepted during STARTING MUST prevent that initialization
from enabling admission, becoming READY, or activating again. Once the launcher
has recorded a process identity and live ownership is verified, cleanup MUST
begin by the next ownership check (at most one 100 ms polling interval in the
worker), with the usual configured stop grace and escalation, not wait for
readiness or the initialization timeout. After the grace, the existing five-second
kill-proof window bounds verification; an unproven exit stays pending and charged.
Cancellation alone is not cleanup:
workers and descendants MUST be verified gone before releasing their runtime,
endpoint, or resource accounting. Until then, uncertain ownership or exit retains
the reservation and keeps admission closed.

Deferral is permitted while no process identity is recorded or its ownership
cannot be verified, not merely because the model is still loading. The accepted
stop MUST remain visible and resume cleanup when ownership becomes verifiable.
An older host peer that cannot stop an in-flight initialization may retain its
existing deferral until initialization settles; status and the acceptance
explanation MUST state this limitation rather than promise immediate termination.

The same ownership boundary applies to an instance stop, an explicit role or host
drain, deletion with `--stop`, and waking sleeping or deep-parked residency. A
later Start may supersede a deferred Stop before a process exists. Once owned
termination can begin, a new Start is refused until verified cleanup; an exact
retry of either command keeps its original receipt.

### 6.4 Durable acceptance and status

Persist the deployment record and accepted operation transactionally before returning its ID. Default CLI stdout contains the deployment ID; diagnostics use stderr; structured output may include acceptance state. No `--wait` means submission returns after durable acceptance, not after readiness.

`--wait` observes the same operation. CLI exit or watch timeout does not cancel it. Status exposes desired state, runtime state, latest operation and error, participants, reservation state, and conditions such as blocked or degraded. An on-demand STOPPED deployment can be a successful accepted deployment, not a failed startup.

A stop receipt acknowledges durable intent, not verified process exit. Desired
state MUST already be STOPPED at acceptance, including for a deferred stop.
Status MUST distinguish the observed initialization or cleanup state from that
intent, expose the pending `administrative_stop_deferred` operation when
applicable, and explain what delays cleanup. The CLI MUST explain deferred
acceptance without treating it as a refusal; older-peer deferral remains explicit.

`stop deployment <name> --wait` MUST refuse before submitting a stop while
the CLI has no bounded all-instance verified-cleanup wait. It MUST exit
nonzero, say stop is asynchronous, and name `keystone status deployment <name>`
to observe cleanup after submitting without `--wait`. A stop receipt alone
MUST NOT be presented as completed cleanup. (T08:
`stop_wait_refusal_explains_how_to_observe_cleanup`.)

| Lifecycle diagnostic requirement | Regression coverage |
|---|---|
| A fresh operator start whose targeted instances are recorded as ready MUST identify those instances as recorded as running, in text and JSON, with the existing nonzero refusal convention; real uncertain cleanup retains its separate refusal. This is ledger evidence, not a new host-liveness probe, and on-demand inference starts retain their look-again outcome. | T08 T30: management action tests and CLI lifecycle output tests |
| A name held by an earlier accepted deployment whose activation failed MUST identify that retained deployment and give commands to retry, replace at its current revision, or delete with cleanup; the accepted object MUST NOT be rolled back automatically. | T02 T30: managed configuration conflict tests and CLI deployment recovery tests |

Use idempotency keys for retries and revision/generation preconditions for mutations. A response lost after persistence must not produce another deployment on retry. Native engine calls are not assumed idempotent: reconcile ambiguous effects instead of blindly repeating a sleep/reload collective. A deployment ID is stable; operations and generations are distinct internal identities.

### 6.5 Idle policy, pre-initialization, and bounded parked sets

The controller owns idle policy; agents must not independently race incoming dispatch with a local sleep timer. After a ready-idle timeout, attempt the selected automatic parking policy or stop under restart-only fallback. After a parked-idle timeout, stop the engine to reclaim its residual state. These idle transitions leave automatic activation enabled.

F2 adds an explicit warm-residency commitment: retain initialized runtimes while
parked, allowing weight rereads during wake. While that commitment is selected,
neither idle expiry nor capacity reclamation may silently stop a retained runtime.
An infeasible warm arrangement queues within its deadline or fails with a capacity
diagnostic; stopping requires explicit policy that relinquishes warm residency or
an authorized administrative/recovery action. Budget every cold, park, and wake
transition, including already parked owners, before increasing resource use.

*Amended 2026-10-08 (owner decision):* a deployment may declare
`lifecycle.activation: explicit`, and a host may state it for every deployment
that may run on it (`lifecycle.activation` in its document). Such a deployment
is started, stopped, parked and woken only by an operator's action (start,
stop, park, pre-initialize, delete, drain): a request neither starts nor wakes
it (§10), and it is never a switch victim, never idled and never reclaimed from
the parked set. It is explicit when its current revision says so or any host
that revision resolved on does; a deployment cannot opt out of its host's
policy. Omitted, `on_demand` keeps the behaviour above, and neither the
deployment's command identity nor any recipe changes. It composes with the
warm-residency commitment, which exempts a deployment from the same automatic
releases but still lets a request start or wake it, and with an operator's
stop, whose refusal stays `deployment_stopped`.

Pre-initialize only an explicit selected set, sequentially under normal reservations: initialize, verify, park, then continue. Defer this work while it would displace active requests. A ready-idle timer does not reset a fairness window already opened for a waiting model.

Enforce both the maximum parked count and aggregate residual budgets. Reclaim least-recently-used eligible parked groups first, coordinating any retained-cache owners separately. Keeping a deployment parked does not exempt it from host limits. An explicit pre-initialize command must fail rather than claim a restart-only deployment is prewarmed.

## 7. Resource contracts and aggregate boundaries

### 7.1 Ownership split

Host policy defines approved inventory, total managed ceilings, category sub-limits, system headroom, storage pools, and local enforcement capabilities. Deployment manifests define requested devices, phase-specific allocations, cache integration and quotas. Shared cache services have their own capacity records and client quotas. The control plane plans reservations; agents enforce local admission.

Deployments must not claim all host resources merely because a runtime's defaults do. Host YAML must not assign one cache amount to every vLLM/SGLang process.

### 7.2 Physical domains, categories, and bounds

Map allocations to physical domains before totaling them. On a unified-memory host, CPU and accelerator allocations may share one domain. On a discrete-GPU host, system RAM and each device's VRAM are distinct. NVIDIA describes DGX Spark's 128 GB as unified system memory [S4]; this is why a CPU weight copy is not extra capacity on the Sparks.

A host-wide managed ceiling includes weights, active KV, private offload buffers, workspaces, parked residue, engine processes, and separately managed service allocations. Host-KV and parked limits are sub-limits, not additional capacity. Category sets may overlap; the physical total uses the union of uniquely owned allocations, never a naive sum of every label or metric.

Track system/agent/router overhead and external workloads through the configured safety reserve and live pressure measurements. Available-memory counters and RSS can overlap or include reclaimable page cache; do not invent precise free capacity from incompatible measurements. Unknown topology or unreconciled usage closes unsafe admission.

The host-memory `memory_source` (`meminfo` or a cgroup-v2 path) is an optional
status description, not an input to capacity or admission. Invalid source text
is discarded before retaining session inventory or exposing status and MUST NOT
be logged, persisted or cause a session refusal. Valid capacity, availability
and freshness evidence remains required; discarding a label never repairs
invalid numbers or authorizes admission.

> **Amended by [ADR 0019](design/adr/0019-discrete-gpu-and-network-endpoint.md)** (owner decision 2026-09-25).

On a discrete-GPU host each GPU's memory is a `device` domain observed from the device; host RAM is a `distinct` system domain. A deployment's derived budget charges both. A device domain without a fresh observation closes admission on that domain (`device_unobserved`) and keeps every reservation charged. One GPU serves one model; Keystone picks the GPU unless the deployment pins one.

> **Amended by [ADR 0035](design/adr/0035-multi-gpu-one-host.md)** (owner decisions 2026-10-25).

One GPU, or with `topology` several identical GPUs of one host, serve one model; Keystone picks them unless the deployment pins them (`devices`, exactly N). A model on N GPUs stays one owner with one allocation in each chosen GPU's `device` domain, each charged one rank (its share of the weights by ADR 0028's formula with `T = N`, its KV cache, the margin, the CUDA context allowance and a communication allowance), and one allocation in the system domain with an engine overhead per rank; admission checks every domain together, so the charge is all or nothing. Process readings are per process and GPU, and each GPU's domain is credited only with the bytes on that GPU. `topology: auto` chooses the smallest N whose per-GPU charge fits the cards' managed limits (never their free memory) at placement and keeps it for the launch's life.

**Observation note (owner decision 2026-11-13, ADR 0035 §8, T16):** GPU
domains may report outside GPU holders, read-only, under the optional
host-to-server `outside_gpu_processes` capability; it is never required for
placement. Snapshot fields are optional `outside_processes` (an array of
`{pid, name, bytes, keystone_state_dir, other_keystone}`, with nullable name and
state directory) and `outside_processes_remainder` (`{count, bytes}`). Both
are absent for unavailable or empty readings. Keep at most 16 rows per GPU,
largest bytes first, summing the rest; names are bounded to 64 characters and
state directories to 512 bytes. Exclude recorded live process identities and
the current Keystone's descendants (ancestor lookup bounded to eight levels).
Use the existing bounded NVIDIA sampler and a bounded process-description pass;
optional diagnostics must stay within the existing observation message bound.
Never read environments, expose arguments other than another Keystone's state
directory, or signal outside processes. This diagnostic does not change
admission accounting or ownership.

Operator diagnostics MUST preserve actionable memory quantities: use MiB
below 1 GiB, KiB below 1 MiB, and bytes below 1 KiB, without changing JSON
numeric fields. A headroom warning MUST label the remaining reserve and
suggest an integral-MiB managed limit only when the current observation and
charged-memory figures prove it admissible and that setting is settable;
neither static validation nor admission comparisons change.

| Diagnostic requirement | Regression coverage |
|---|---|
| A 43 MiB shortfall prints `43 MiB`, not zero GiB; advice is explicitly for the current snapshot. | T14: `operator_quantities_preserve_small_nonzero_values`, `headroom_names_remaining_reserve_and_current_integral_mib_limit` |
| Every resource-control bound names its field, rejected value and inclusive range or violated relationship, without changing accepted values. | T14: `resource_control_bounds` |
| A quantity with fractional bytes is refused with an input-derived integral-MiB alternative, never silently rounded. | T14: `fractional_bytes_suggest_input_derived_integral_mib_without_rounding` |

### 7.3 Reservation lifecycle

| Owner/state | What stays charged |
|---|---|
| Catalog-only or stopped engine | No engine RAM reservation after verified cleanup; surviving cache services and persisted storage remain charged. |
| Activating group | Full per-host activation peak, including staging and temporary allocations. |
| Ready group | Serving reservation, including its provisioned private cache budgets. |
| Parked group | Verified retained footprint plus conservative residual reservation; retained host-cache allocations remain charged. |
| Independent cache service | Its own allocation once, regardless of how many deployments use it. |
| Persistent namespace | Allocated quota/reservation or actual usage under a defined storage policy until safely reclaimed. |

For each domain, require all retained owner reservations plus the candidate's activation reservation to fit the effective managed ceiling. Do not double count the candidate's own existing parked reservation when replacing it with an activation reservation; validate the transition's true peak. Other parked engines and shared services remain included.

Use peak reservations conservatively. Sampled usage below the reservation does not authorize unsafe overcommit. Observed usage above a reservation triggers a blocked/degraded condition and recovery; it is not hidden by the ledger. Device exclusivity and aggregate budgets are separate constraints: disjoint GPU pools on one host still compete for host RAM and disk.

F2 also supports explicitly shared GPU assignments: independently managed vLLM and
SGLang deployments may serve concurrently on the same device when all assignments
permit sharing and their transition/serving budgets fit. Exclusive assignments still
conflict with any other owner's overlapping assignment. Capacity checks alone do not
override exclusivity, and shared execution does not promise performance isolation.

### 7.4 Cache example and shared services

If host-KV capacity is 16 GiB, A retains 9 GiB, and B requests 8 GiB, B is blocked: 17 GiB exceeds the boundary. First reclaim A through a supported cache operation, stop an eligible owner, or wait. Do not assume parking released A's private host cache. Do not shrink B's requested allocation silently.

If A and B use the same 16 GiB shared cache service, charge the service's physical allocation once. Client quotas partition its usable capacity; they are not a second physical charge. Account for the service's own metadata/overhead separately from usable cache bytes where necessary. LMCache documents an isolated eviction policy with per-namespace quotas [S7]; Keystone must verify the selected backend's actual quota behavior rather than infer it from a connector name.

*Amended 2026-10-22 by [ADR 0033](design/adr/0033-lmcache.md) §6 (owner decision 2026-10-21):* LMCache (ADR 0033) runs as a private server per deployment instance, never shared: its pool (by default sized to hold one full context of the deployment's model after LMCache's eviction, at least 4 GiB and at most the host's `host_kv_limit`) and its measured overhead are charged to the instance in the system domain, count against `host_kv_limit` and stay charged while the model is parked. LMCache's soft limits never replace these reservations.

*Amended 2026-10-28 by [ADR 0034](design/adr/0034-lmcache-by-default.md) §4 (owner decisions 2 and 3 of 2026-10-27):* with `lmcache_pool: auto`, the default, the pool of a launch is `max(4 GiB, ceil_GiB(C × B / 0.64))`: B the context fit's KV bytes per token, C the launch's context (declared, else fitted), 0.64 the share LMCache's rendered eviction (`--eviction-trigger-watermark 0.8 --eviction-ratio 0.2`) is sure to keep; capped at the placed host's system-domain `host_kv_limit` less the deployment's own host-KV bytes (whole GiB, at least 1 GiB), and 4 GiB on a host that states no limit or when B or C is unknown. A pool that keeps fewer tokens than one full context is a warning (`lmcache_pool_short`), never a refusal. When the host-KV room left cannot hold an automatic pool under `lmcache: auto`, the pool shrinks to the room in whole GiB (at least 1 GiB) with the warning, and with less than 1 GiB left the launch runs without LMCache (`host_kv_room`); a stated `lmcache_pool` or `lmcache: required` waits or is refused as before.

Remote stores require one shared resource identity and quota authority. Each host must not independently assume ownership of the store's full capacity. Separate logical pools on the same filesystem also share a real free-space boundary.

### 7.5 Enforcement and reclamation

Distinguish admission enforcement, backend limits, supported OS/filesystem controls, and observation/recovery. A YAML value is not automatically a hard GPU-memory cap. Expose the enforcement level and verification status of each resource contract.

Adapters translate granted budgets to engine/cache settings with explicit units and scope. vLLM documents per-instance GPU utilization, per-GPU explicit KV bytes, and TP-group-wide offloading size [S5]. Normalize these before rendering commands. A group budget must not be multiplied accidentally by assigning it in full to every rank.

ADR 0014 amendment A26 adds SGLang's Inkling2 loop layout: context from
`text_config.model_max_length` when `max_position_embeddings` is absent,
physical weight layers distinct from execution visits, global and
sliding-window visit caches, BF16 convolution slots and speculative
windows, and the bundled DSpark draft. Unknown shapes, overrides or
precision are not dense-model approximations. Byte-grant fits account for
these pools together. Fixed-share launches report native KV/state capacity
as unknown until observed; a declared context is a requirement, not proof
that the native pools admit it.

Prefer fixed, verified allocations initially. Runtime resizing is supported only where a backend exposes safe semantics. Reclaim through backend eviction, release, or owned-service shutdown; never delete live store internals blindly. Reclamation completes only after verified release. Required caches block activation on failure; optional caches may use a separately validated cache-disabled path or recompute safely.

## 8. Runtime profiles and the engine/launcher contract

A host may approve several profiles: stock vLLM, one or more patched vLLM builds, and SGLang. The deployment names a profile; the host resolves its local command. Global profile names do not prove matching builds across hosts.

### 8.1 Launch contract

A managed profile supplies an executable and argument array, controlled environment, working directory, permissions, ownership mechanism, endpoint discovery, and stop semantics. No implicit shell interpolation. Administrator-authored scripts are trusted execution, not a sandbox.

**Native-compatible:** append the engine-native argument tail to the configured launch prefix. A wrapper replaces itself with the engine or remains foregrounded, forwards signals, waits, and propagates exit status.

**Custom/fixed recipe:** an explicit mapping supplies model/rank/port parameters through approved arguments or a file. Hidden fixed settings are declared and validated. Such a script is not advertised as arbitrarily configurable.

A process that backgrounds children and exits without a durable ownership handle is invalid. Container/service launchers must track actual container/service identity; killing a CLI wrapper is not complete cleanup. A host script must not secretly launch remote ranks beyond the participating agents' ownership.

Engine initialization may allocate substantial memory before readiness. Reservations and private endpoint settings must be in place before launch. Runtime executables, material scripts/configuration, environment identities, and checkpoints are fingerprinted; updates do not silently mutate active deployments or reuse a superseded binding identity. Keystone validates a recipe's shape and the host's capacity to hold it; whether the recipe works is the user's responsibility (ADR 0011).

Custom and patched engine builds are first-class (ADR 0008, owner decision 2026-09-23). An engine installation is fingerprinted when the host registers it: the engine package's version and a `sha256:` digest over its files. A launch that measures a different fingerprint flags the drift in the host's status and the event journal, and is refused (`installation_drift`) only when the installation's host policy says `installation_drift: refuse`; the default is `warn`. Keystone MUST NOT compare installation files to hard-coded hashes and applies no permission rule to them. The engine internals Keystone hooks are probed by shape at launch (import, attribute or signature presence, record fields, served routes); a missing capability refuses only the feature that depends on it with a closed `capability_missing:<name>` reason, and serving without that feature stays available.

#### 8.1.1 Kernel-build deadline diagnostics

*Amended by ADR 0014 A27 (2026-12-02; T55):* at its watched startup bound,
a vLLM, SGLang or Python TensorFold adapter whose last owned-group observation
contains a compiler MUST emit the local `kernel_build_timeout` reason,
including restart-only wakes. This observation is neither readiness nor
proof of build progress. The last 500 ms poll can miss a build ending before
expiry, in-process Triton/NVRTC, or compilers outside the group; generic tool
names and stuck compilers inside the group count, but unrelated external
compilers cannot match.
The diagnostic MUST NOT extend the deadline or release resources early:
admission remains closed and accounting remains charged until owned cleanup
is proven. A failed Initialize is terminal; a wake retains its existing
`wake_uncertain` lifecycle state while cleanup is pending. After cleanup,
an explicit Start or policy-eligible inference activation may start afresh;
the failed Initialize MUST NOT implicitly relaunch. An observed build timeout
MUST NOT trigger LMCache `auto`'s without-connector fallback; ordinary startup
failures retain the existing once-only fallback.

The existing vLLM/SGLang default remains
`min(120 s + 10 s/GB + 480 s, 1800 s)`, bounded by the request deadline.
Explicit Initialize and wake controls remain unchanged. The host's
`resource_policy.queue.request_deadline` defaults to 1800 s and permits at
most 3600 s; raising it also increases the inference-request waiting bound.
Keystone does not remove the engine's kernel cache. With a writable,
persistent engine cache, a new start continues finished compilation units;
an unfinished unit restarts. An ephemeral or read-only cache offers no such
reuse guarantee.

Local Initialize records the typed operation `error_code`; a wake retains
its existing uncertainty code. Its build-specific status/UI hint is exposed
only while the wake is the latest operation: the owed Stop normally replaces
it at once. The wake journal and owning-host log retain the observation.
There is no new management envelope. Enrolled-server results remain generic
until a separate wire change carries this distinction. Stop during Initialize
retains §6.3's ownership and version-skew limitations.

### 8.2 Parameter ownership

Deployment recipes contain engine tuning; host profiles contain launch context and fixed local constraints. The adapter constructs one effective command, not a blind concatenation of conflicting flags.

Keystone controls or validates device assignment, process ownership, bind addresses, private ports, public/upstream model mapping, distributed ranks, rendezvous data, granted memory/cache settings, and required lifecycle prerequisites. Reject conflicting overrides, duplicate reserved flags, or hidden configuration-file values. Unknown ordinary engine arguments may be passed through subject to operator policy; security-sensitive code-loading or path options are not unrestricted inference-client inputs.

Preserve the original engine's supported arguments where possible. Do not place every new kernel flag into the generic control-plane schema. `inspect deployment --effective-config` exposes the resolved command and provenance with secrets redacted.

A deployment's `engine_config` carries typed common parameters per engine family and, only when the deployment sets `accept_extra_args: true` and host policy allows it, ordinary engine arguments passed through unchanged. Reserved settings are refused at deployment and verified again after the engine's own parser resolves them. Code-loading, path, listener and egress options require the host installation to approve them by name. *Amended by ADR 0014 Amendment A3 (owner decision 2026-09-25):* vLLM `--speculative-config` is approved by name and then admitted key by key: a closed key list, scalar values, and a draft model inside the approved paths. A checkpoint is identified by a content digest recorded when the deployment is accepted and re-verified before every launch and wake (ADR 0014).

<a id="checkpoint-sizing-diagnostics"></a>
*Amended by [PR 333](https://github.com/shardiolabs/keystone/pull/333)
(Refs [#332](https://github.com/shardiolabs/keystone/issues/332)):*
Checkpoint weight sizing remains whole-tree recognized-weight counting;
an index does not exclude any weight file or change the checkpoint digest.
Transient evidence may describe recognized weight files outside the safe
root shard names in a valid `model.safetensors.index.json` of at most 32 MiB.
It MUST summarize all such files by count and total bytes, with at most the
three largest files listed. Listed paths MUST be relative, at most 256 bytes,
contain only ASCII letters, digits and `._-/+=@`, and contain no traversal
components; other names remain counted but unlisted. The serialized evidence
MUST not exceed 4096 bytes. Missing, empty, malformed, oversized or unsafe
indexes produce no outside-index evidence. Missing referenced shards do not
prevent describing files outside the named set. Evidence MUST NOT change sizing,
checkpoint identity or source-store disk accounting, and malformed evidence
MUST NOT reject a measurement. Diagnostics MUST run only for control-plane
sizing and digest measurement, never launch, wake or park verification.

A non-positive derived KV refusal MUST show the actual `request_bytes`,
`weight_bytes`, `margin_bytes` and `derived_kv_cache_bytes`, plus
bounded guidance in the existing stored diagnostic, visible through refusal
status. `weight_bytes` means the weights this instance is sized with, not
necessarily the whole checkpoint's weight total.
Outside-index files are not necessarily redundant or unused by the
engine. For a Hugging Face source, guidance may recommend explicit source
file selection only after checking every file the loader needs; otherwise
the operator can adjust memory limits or placement and reapply the deployment.
The existing `checkpoint_unusable` refusal code MUST remain unchanged.


*Amended 2026-10-21 by [ADR 0031](design/adr/0031-custom-engines.md) §4 (owner decision 2026-10-20):* a custom engine (a runtime profile of kind `custom`, registered from a host-approved manifest) is a custom/fixed recipe in §8.1's sense: the manifest is the whole argument vector after the executable, executed without a shell, and its placeholders (`{host}`, always `127.0.0.1`, the leased `{port}`, `{model_dir}`, and optionally `{served_name}`, `{context_length}` and the per-launch `{api_key}`) are the only substitutions. Keystone does not know the program's options, so it does not validate its flags: it cannot refuse a conflicting or reserved one, read a hidden configuration file, or verify rendered values after the engine's parser. A deployment cannot add to the command: `accept_extra_args`, `extra_args`, parsers, `memory` and every typed engine field are refused `custom_field_unsupported:<field>`, and `engine_config` takes only `context_length` and `env`. The option that matters most is verified after the fact: once readiness passes, a launch whose owned processes hold a TCP listener off loopback is stopped and fails `custom_listener_exposed`.

*Amended 2026-10-22 by [ADR 0033](design/adr/0033-lmcache.md) §11 (owner decision 2026-10-21):* the LMCache connector settings are reserved: SGLang's `--enable-lmcache` and every `--lmcache-*` option are owned and rendered by Keystone; a vLLM `--kv-transfer-config` naming an LMCache connector (`LMCacheConnectorV1`, `LMCacheMPConnector`, a `kv_connector_module_path` under `lmcache.`, or either inside a `MultiConnector`) is refused from `extra_args` in every spelling (`invalid_config`), while another connector stays an approval option and turns LMCache off for the deployment; `LMCACHE_*` is reserved in every engine's environment (`engine_env_reserved:<name>`).

*Amended 2026-10-25 by [ADR 0035](design/adr/0035-multi-gpu-one-host.md) §4 (owner decisions 2026-10-25):* for a model on N GPUs of one host Keystone renders the tensor-parallel size and the device list: vLLM `--tensor-parallel-size N --distributed-executor-backend mp`, SGLang `tp_size` N with `base_gpu_id` 0 and `gpu_id_step` 1, llama.cpp `--split-mode layer`, `--tensor-split` from the per-GPU grants and `--main-gpu 0`, and `CUDA_VISIBLE_DEVICES` listing the chosen GPUs in rank order. These stay reserved in every spelling; a size or device list the engine's own parser resolves differently refuses the launch (`tp_drift:<field>`).

*Amended by [ADR 0037](design/adr/0037-opentelemetry-trace-context.md) §7 (owner decision 2026-10-27, question 7), amending ADR 0014 §8:* the engines' tracing options are owned by Keystone in every spelling, whatever the host approves, and are no longer approval options: vLLM `--otlp-traces-endpoint` and `--collect-detailed-traces`; SGLang `--enable-trace`, `--otlp-traces-endpoint`, `--otlp-service-name` and `--trace-modules`. `OTEL_*`, `SGLANG_TRACE_*`, `SGLANG_OTLP_*`, `TRACEPARENT` and `TRACESTATE` (compared upper-cased) are reserved in every engine's environment (`engine_env_reserved:<name>`). With the host's `observability.tracing.engines: on` Keystone renders vLLM 0.31.0 or newer with `--otlp-traces-endpoint <endpoint>`, `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf`, `OTEL_SERVICE_NAME=vllm` and `OTEL_RESOURCE_ATTRIBUTES` naming the deployment and instance, and SGLang 0.5.22 or newer with `--enable-trace --otlp-traces-endpoint <endpoint> --otlp-service-name sglang`, `OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf` and `SGLANG_TRACE_LEVEL=1`; `--collect-detailed-traces` is never rendered and `SGLANG_TRACE_ASYNC` stays off. Every other launch runs without engine tracing, with the closed reason `host_off`, `engine_unsupported`, `group`, `retention_zero` or `not_installed` (the launch-time check by shape of the OpenTelemetry packages, executing nothing), decided once per launch and shown per instance by status.

*Amended by ADR 0014 A25 (§20, T52):* a vLLM or SGLang deployment may declare
`engine_config.memory.share`, a number from 0.01 through 0.99 with at most ten
decimal places. Keystone MUST render that numeric share unchanged as
`--gpu-memory-utilization` or `mem_fraction_static`; both raw options remain
reserved. The field MUST NOT coexist with `memory.request`, `memory.kv_cache`
or explicit `resources`. Other engines MUST refuse it by name.
`context_length` is required: it is the requested context, not a claim that an
unmeasured native KV/state pool fits it. Keystone MUST NOT derive token or state
pool caps from the fixed share's reservation ceiling.

Without a declared `memory.startup`, admission MUST charge
`ceil(share × physical_total_ceiling)`, never a smaller amount derived from
startup free memory, plus the existing non-pool overhead and startup allowances.
With both fields declared, cold and Ready MUST charge the declared peak plus
the fixed device allowance and applicable communication allowance, with no
derived request, unified margin or loader placeholder. A peak below the old
steady estimate MUST NOT be refused. The peak MUST be positive, at least the
checkpoint's measured weights (`fixed_share_startup_below_weights` otherwise),
and no greater than domain capacity (`fixed_share_startup_exceeds_capacity`
otherwise). On unified memory the physical ceiling MUST be the domain's fresh
observed capacity, the same cgroup-aware observation admission uses, not a
policy budget; missing or stale capacity MUST refuse. An integrated GPU need
not report a separate memory total. Discrete memory retains the policy ceiling
`managed_limit + free_reserve`; launch MUST observe every selected card's total
and refuse a missing total or one above that ceiling, and a declared peak above
the observed card capacity.
Unified fixed-share launch MUST refuse `fixed_share_total_exceeds_ceiling`
when the current engine-visible physical total exceeds the current memory
ceiling, proving a tighter cgroup whose limit the profiler does not honour.
A changed frozen denominator alone MUST NOT be reported as that refusal.
At standalone role startup, a changed unified total MUST materialize the
persisted deployment document as a new revision through ordinary configuration
acceptance, with fresh admission and an event recording both totals; unchanged
totals MUST NOT create a revision. An accepted server-and-host revision whose
fresh observed capacity differs in either direction MUST refuse before admission
with `fixed_share_memory_total_changed`, both totals and a request to deploy it
again. Its immutable charge MUST NOT be silently changed or launched stale.
Missing or stale observations MUST still refuse. Lower startup availability
alone MUST NOT be treated as a total mismatch.
Discrete memory retains separate host-RAM accounting: the declared peak is the
card's part, not the host-RAM charge. Unified memory retains its unified margin
only without a declared peak. A stored measured peak MUST NOT replace a declared
charge on later starts. The complete charge MUST fit both the managed limit and
current availability with the existing free-reserve rule.
Before Ready, a measured startup peak above its charged ceiling MUST fail
`fixed_share_peak_exceeds_charge` and stop the owned engine through normal
failed-launch settlement, never silently increase the charge. The sampler's
attribution and missed-spike limits, SGLang's concurrent-release assumption,
and the release-gate follow-up are explicit in A25.
Measured peaks within the charge continue to replace derived placeholders,
never declared startup bytes. Omitting `share` MUST preserve existing
configuration and command fingerprints.

*Amended by ADR 0019 (2026-11-30, #244; T54):* a discrete first start's
derived system-memory charge MUST account for the engine's loader, never
below its existing host overhead and CPU-backup charge. Estimates MUST
distinguish vLLM's eager loader from the conservative default; mmap GGUF
keeps its file-backed floor.
A loader-dependent host estimate MUST wait for weight sizing when the bytes
are unknown, but MUST NOT require the full digest to finish.
Unmeasured system estimates above the managed limit follow ADR 0015's solo
first-start rule when the steady system charge fits; cards never gain that
exception. Declared budgets and stored measurements retain precedence.
The card's declared fixed-share peak does not declare its separate host RAM.
Validation with a host MUST expose both domain charges before launch.

### 8.3 Adapter operations

| Operation | Contract |
|---|---|
| Inspect | Report identity, observed engine state, advertised control capabilities, and available observations. |
| Render/validate plan | Resolve native parameters, topology, budgets, endpoints, and profile prerequisites without starting work. |
| Check readiness | Establish model-specific usability, not only liveness. |
| Prepare to park | Establish quiescence and supported cache-write coordination. |
| Park | Execute the selected release strategy and report observed outcomes. |
| Restore | Restore all required components and allocation classes before readiness. |
| Observe/cancel work | Provide explicit acknowledgement semantics where supported; otherwise report uncertainty. |

Launch, terminate, owned-handle inspection, and exit reporting belong to the launcher. Reservation policy, retries, fallback, timeouts, and fairness belong to the controller. An adapter MUST NOT secretly start a competing process or acquire its own conflicting pool reservation.

### 8.4 Withdrawn

Capability qualification was withdrawn by ADR 0011. The section number is kept so
that references in §20 remain stable. Recipe ownership is stated in §8.1.

## 9. Engine-specific integration boundaries

### 9.1 vLLM first

Current vLLM documentation distinguishes level 1, which keeps a CPU weight backup, from level 2, which discards weights and KV while retaining some buffers. The documented online deep-sleep path is `POST /sleep?level=2`; restoration wakes weight allocations, invokes `reload_weights` through the collective RPC interface, then wakes KV allocations. Online controls require startup configuration including sleep support and development mode [S1].

The vLLM adapter wraps this in Keystone admission and resource checks. Waking allocations alone is not successful restoration. A functioning plain restart-only deployment is the baseline before enabling this optimization.

**Security gate:** vLLM's security documentation warns against enabling development mode in production and identifies the collective RPC surface as dangerous [S2]. The initial deep-parking path is an explicitly authorized, isolated experimental integration, not a production-safe claim. It is enabled unless host policy forbids it. Private binding and a narrow ingress are necessary controls but do not erase that upstream warning. Production readiness requires a separately reviewed supported control path or appropriate engine changes. Owner decision 2026-09-17, reaffirmed 2026-09-22 (ADR 0012): deep parking is enabled by default and a host opts out with `security.deep_park: disabled` on the runtime profile; standalone opts out with `KEYSTONE_DEEP_PARK=off`. Default enablement is not a production-safety claim: development controls stay on loopback behind the per-launch key guard, are never reachable through host ingress or the router, and status marks every profile that uses them.

*Amended 2026-10-22 by [ADR 0033](design/adr/0033-lmcache.md) §7 (owner decision 2026-10-21):* with LMCache (ADR 0033), a parking residency uses LMCache only on an engine version, model type and GPU combination qualified live for it; on any other combination the deployment keeps its residency and runs without LMCache. A `restart_only` deployment uses LMCache, and its LMCache server survives the restart.

*Amended 2026-10-28 by [ADR 0034](design/adr/0034-lmcache-by-default.md) §§1, 3a (owner decisions of 2026-10-27):* A parking residency uses LMCache with engine-driven transfer: by default only on a certified (qualified) combination, and under `lmcache: required` on any other as an uncertified setup. The LMCache server then never maps the engine's KV, so a park releases it; the engine's worker copies each chunk through host memory to the server. A `restart_only` deployment keeps LMCache-driven transfer until live rows LC16 and LC18 pass.

*Amended 2026-10-25 by [ADR 0035](design/adr/0035-multi-gpu-one-host.md) §9 (owner decision 3):* a model on several GPUs of one host parks and wakes with the same collective calls; the evidence is per GPU: a park settles only when every chosen GPU's bytes held by the launch's processes are at or below that GPU's parked budget, a wake only when they are above it, and a GPU without a fresh reading leaves the change unsettled with the full charge kept. Deep parking at N > 1 is enabled per engine in its local multi-GPU support data only once its live row passes (MG4); until then such a deployment that states no residency resolves `restart_only`, and one that states `deep` or `host_backed` is refused `capability_missing:deep_park`.

*Amended 2026-10-27 by [ADR 0036](design/adr/0036-embeddings.md) §7.2 (owner decision 2026-10-27, question 2):* an embeddings deployment runs vLLM's pooling runner (`--runner pooling`) and parks `deep` with the same sleep and wake calls and the same evidence as a chat deployment, with the embedding canary (§6.1) after every wake. Whether the sleep path behaves the same with a pooling runner is qualified by live row EM9; until it passes nothing about it is claimed.

### 9.2 SGLang immediately next

SGLang documents memory-saver startup support, release/resume APIs, no ongoing requests before release, and disk-based weight updates. Releasing KV invalidates live cache contents [S3]. Verify its actual release, retained-copy, and restoration behavior on authorized hardware rather than assigning vLLM level numbers to it.

Use the same controller, launcher, resource contracts, queues, and conformance tests. SGLang is not postponed behind a dashboard, plugin marketplace, or a general cluster scheduler. Restart-only support is valid when the declared tier is `restart_only`. A build whose launch-time probe lacks the memory saver hooks or the release, resume and reload routes still serves `restart_only`; a `deep` launch or a Park on it is refused with `capability_missing:deep_park` and the launch left unchanged (§8.1).

*Amended 2026-12-02 (owner decision, issue #302):* Placement remains asserted against fresh
NVIDIA inventory at the native gate. Native startup refusals use closed
categories, never exception text or input values: `placement_mapping_missing`
for a missing trusted mapping, `placement_digest_mismatch` for disagreement with
the launch's published digest, `placement_observation_failed` when observation
cannot complete, and `placement_mismatch` when placement cannot be established.
The decision is to keep the launch error channel code-only, although issue #302
requested digest values. Neither digest is disclosed there. The web UI's host
page or authenticated host configuration shows the host's published digest;
the effective deployment configuration is the acceptance snapshot, not the
launch-frozen value.

*Amended 2026-10-22 by [ADR 0033](design/adr/0033-lmcache.md) §7 (owner decision 2026-10-21):* with LMCache (ADR 0033), a parking residency uses LMCache only on an engine version, model type and GPU combination qualified live for it; on any other combination the deployment keeps its residency and runs without LMCache. A `restart_only` deployment uses LMCache, and its LMCache server survives the restart.

*Amended 2026-10-28 by [ADR 0034](design/adr/0034-lmcache-by-default.md) §§1, 3a (owner decisions of 2026-10-27):* A parking residency uses LMCache with engine-driven transfer: by default only on a certified (qualified) combination, and under `lmcache: required` on any other as an uncertified setup. The LMCache server then never maps the engine's KV, so a park releases it; the engine's worker copies each chunk through host memory to the server. A `restart_only` deployment keeps LMCache-driven transfer until live rows LC16 and LC18 pass.

*Amended 2026-10-25 by [ADR 0035](design/adr/0035-multi-gpu-one-host.md) §9 (owner decision 3):* on several GPUs of one host every scheduler process enrols its own memory-saver map; a park settles only when the weights and KV regions are unmapped on every chosen GPU, a wake only when they are mapped on every GPU, and a missing or disagreeing GPU is unknown, which fails closed. The gate of §9.1 applies, with MG5 as SGLang's row.

*Amended 2026-10-27 by [ADR 0036](design/adr/0036-embeddings.md) §7.2 (owner decision 2026-10-27, question 2):* an embeddings deployment runs SGLang with `--is-embedding` and parks `deep` with the same release, resume and reload calls and the same evidence as a chat deployment, with the embedding canary (§6.1) after every wake. Whether release and resume behave the same on an embedding server is qualified by live row EM9; until it passes nothing about it is claimed.

Restart-only is not sufficient to close F2: the owner requires parking and
restoration verified live on authorized hardware for a selected recipe of each engine, sequential preinitialization,
concurrent serving when capacity permits, and repeated pressure-driven warm switching.
Per-deployment ports, credentials, resource accounting, and management API/CLI wiring
are F2 prerequisites. Unknown work is not proof of safe quiescence for parking; an
uncertain drain must reconcile or fail within its bound. The approved
[F2 design](design/milestones/f2-sglang-design.md) defines these requirements and the
snapshot/event contracts for a future UI; UI implementation remains later work.

### 9.3 TensorFold

> **Added by [ADR 0023](design/adr/0023-tensorfold-engine.md)** (owner decision 2026-10-01).

TensorFold has no sleep, release or unload API and no API key. Its deployments are
`restart_only`: parking drains, waits for TensorFold's own `/health` to report no
running request (an engine that has exited, does not listen or does not answer
within the bound reports none), stops the owned process and verifies its exit;
waking launches the same pinned contract again. `deep` and `host_backed` fail
resolution with `capability_missing`. A TensorFold deployment states its
`resources` and its `context_length`, which fixes the engine's KV allocation;
TensorFold has no flag that caps its memory. *Amended 2026-10-03 by
[ADR 0025](design/adr/0025-standalone-memory-limits-and-tensorfold-cap.md):* the
context does not bound a CUDA engine's growing caches, which TensorFold sizes from
the machine's free memory; Keystone launches it with its declared Ready allocation
as its cap (`TENSORFOLD_CUDA_MEMORY_LIMIT_GB`, honoured from 0.6.3). *Amended
2026-10-03 (owner decision, ADR 0023 §4):* TensorFold decodes the deployment's
`max_concurrent_requests` together (`--parallel`), 8 when undeclared; `--parallel`
in the deployment's or host's arguments wins, and beside a declared count is
refused. The engine listens on loopback only,
so local processes can reach its port; Keystone's routed path is the only network
path to it. Its first start builds CUDA extensions into a private per-version
directory, so registration checks the build toolchain on the engine's closed PATH
and the first start's bound is 1800 s.

*Amended by [ADR 0039](design/adr/0039-tensorfold-1.md):* TensorFold's native line
(certified 1.0.0 and 1.1.5) is a native binary registered from its release directory
(`bin/tensorfold-native`), without a build toolchain. Other native versions and
checkpoints run as uncertified setups. It serves one GPU and no group, `restart_only`.
It is ready on `/health` `status: ok` with the served name, and idle when `/metrics`
`tensorfold:requests_running` and `tensorfold:requests_waiting` are both 0. It admits
every stream at its full window at start, so its declared resources cover the model and
`max_concurrent_requests` full-length streams.

### 9.4 Later backends

A compatible Metal or other server can begin with an approved restart-only profile. Hardware branding does not permanently determine its policy. The agent need not import the engine's runtime libraries simply to control an external process.

> **Added by [ADR 0029](design/adr/0029-llamacpp-engine.md)** (owner decision 2026-10-09).

llama.cpp's `llama-server` begins this way: one GGUF model per deployment, `restart_only`, registered as a bare binary with `engine add`. `deep` and `host_backed` fail resolution with `capability_missing` until llama.cpp offers an on-demand sleep and wake that a deep-park decision can adopt.

> **Added by [ADR 0031](design/adr/0031-custom-engines.md)** (owner decision 2026-10-20; amendment A1, 2026-10-21).

Custom engines follow the same path for a program Keystone has no integration for. `keystone engine add --custom <executable> --name <profile> --manifest <file>`, confirmed by the host administrator on a terminal or with `--yes`, executes nothing and records the manifest (the argument template, the API it serves, `chat` or `decisions`, and an optional health path, idle signal and version) with its digest in `custom-engines.yaml`, beside `engines.yaml`. A custom engine is `restart_only` (`deep` and `host_backed` fail resolution with `capability_missing:deep_park`), runs one process per instance on one machine (a `topology` is `group_shape_unsupported:custom`), states its `resources`, is fingerprinted over its executable and, by default, its whole environment with the interpreter, and is placed only on a host that declares the capability `custom_engines` (`host_capability_missing:custom_engines`). A deployment with `api: decisions` meets §15.1's document check first, so its `topology` or parking residency is refused with that check's wording (ADR 0031 amendment A1).

> **Amended by [ADR 0035](design/adr/0035-multi-gpu-one-host.md) §4** (owner decision 5, 2026-10-25).

With `topology: {tensor_parallel: N}` llama.cpp spreads one model over N GPUs of one host by layer: Keystone renders `--split-mode layer`, `--tensor-split` from the per-GPU grants and `--main-gpu 0`, and pins `NCCL_SOCKET_IFNAME=lo`. `row` and `tensor` stay reserved. It stays `restart_only`.

As of 0.3.0, TensorRT-LLM is no longer a built-in engine ([ADR 0038 amendment](design/adr/0038-tensorrt-llm-engine.md)). A saved profile or deployment can still be listed. A start that names the removed profile reports `engine_unavailable_in_release:tensorrt_llm` (CLI exit 5), names the profile and gives its removal command. It does not start an engine or reserve resources.

## 10. Routing, waiting, draining, and fairness

The first inference surface is `GET /v1/models` and streaming/non-streaming `POST /v1/chat/completions`. List configured enabled public IDs without waking them. Live conditions belong in management status. Do not claim full API equivalence for embeddings, Responses, native endpoints, or other surfaces without contracts and tests.

[ADR 0050](design/adr/0050-named-inference-keys.md): the server or standalone router checks an active inference key on each request, including model discovery, before admission. Revoking a key refuses new requests on existing connections; waiting and streaming work already accepted finishes. Keys share all ordinary deployment and queue bounds. With authentication off, keys are inactive.

Note (2026-10-17, ADR 0030 §§2, 5): the inference surface also includes non-streaming `POST /v1/systemone` (decision requests) for deployments with `api: decisions`. It shares the chat endpoint's API key, body bound, lookup by `model`, waiting, activation, admission, instance selection and request lease. Its request has its own closed contract: `model` (non-empty string), `state` (required: a string, an object or an array of messages; null is passed to the engine), `questions` (a non-empty object of question id to an object with `type` `noul`, `choice` or `score`, optional `instructions` (a string, object or array) and optional `criteria`: an object for `choice` and `noul`, an array for `score`), and optional `images` and `files` (arrays of strings); any other field, engine extensions such as SGLang's `chat_template_kwargs` included, is `400 invalid_request` before activation. The router checks shapes only; counts and question semantics are the engine's to judge. It is forwarded as one JSON body with `model` replaced by the served name, and its answer is read whole (at most 16 MiB) and returned with `model` replaced by the public name and the engine's `usage` unchanged. Only a whole, unambiguous JSON object whose `answers` is a non-empty object of objects each naming a `type` is completion evidence; an engine 400, 413 or 422 with a complete JSON body is relayed as `engine_rejected`; an engine 5xx other than 503 with a complete JSON object body is relayed as `engine_error` and leaves the request `cancelling` (amended 2026-10-17, below); anything else is uncertain and never replayed. With no first-token event, the whole answer is due by the request deadline. A chat deployment asked on `/v1/systemone`, or a decisions deployment asked on `/v1/chat/completions`, is refused with HTTP 400 `api_mismatch`, naming the endpoint to use, before any activation. The host ingress forwards exactly this path besides chat completions, with its own body check and its 8 MiB bound. `GET /v1/models` entries carry `keystone.api` (`chat` or `decisions`).

Note (2026-11-04, [ADR 0041](design/adr/0041-extraction-models.md) §3): `POST /v1/systemone` has a second closed shape, chosen by the deployment's `api`, never the body. Decisions retain `questions`; extractions take `fields`. Carrying the other API's key, whatever its value (including null or when both keys are present), is HTTP 400 `api_mismatch` before waiting or activation. Other deployment APIs refuse this path; extraction deployments refuse chat completions and embeddings, naming `POST /v1/systemone`. The router authenticates, checks `X-Request-Id`, reads the bounded body and `model`, looks up the deployment (`unknown_model`), checks the API, then validates the contract before waiting, activation, admission and leasing. For decisions too, an unknown model is now reported before a malformed contract. API and field types come from the current frozen revision.

The closed extraction contract, field names, nine types and setting shapes are specified in ADR 0041 §3 and [Extraction requests](guide/requests.md#extraction-requests). `state` has no default and may be absent or empty only with non-empty images or the accepted single-PDF `assets` input. With a PDF, non-empty `state` may only be the sole asset key; text plus PDF and images plus PDF are refused. Settings are accepted on every field type when their shapes are valid, except `null_threshold`, which is scalar-only (`text` through `duration`); cross-setting semantics belong to the engine. `items` is required for lists and `min` and `max` for estimates and forecasts; `horizon` is optional. Unknown members or invalid setting shapes are HTTP 400 `invalid_request` naming them. A type absent from the frozen custom profile's `field_types` is HTTP 400 `field_type_unsupported`, naming field and type, before waiting or activation.

Extractions use decisions' API key, body bound, lookup by model, waiting, activation, admission, instance selection, leases, request IDs, trace context and metrics. The engine receives the served model name; the whole response returns with the public model name. Completion evidence follows decisions: a whole JSON object whose `answers` is a non-empty object of objects each naming a string `type`; complete JSON engine 400, 413 or 422 answers are `engine_rejected`; other outcomes remain uncertain. The response is read whole up to 16 MiB; a longer response is uncertain, never replayed and held until the instance stops. Individual answers are not otherwise judged on the request path, except for PDF evidence: returned `state_text` is mandatory, reported text spans must match it in Unicode code points, and optional page evidence must use positive one-based page numbers or null where no single page applies (ADR 0041 §3). Invalid PDF evidence remains uncertain, never completed against the asset key. Engine limits beyond the contract and body bound return as engine rejections. Ingress chooses the contract from the launch's `api` and checks its own 8 MiB body bound (HTTP 400 above it). A request cut by a hang-up or deadline before its whole answer settles only at the next verified stop; the restart for held requests applies. A complete engine error leaves it `cancelling`, settled on the manifest's idle signal when present, otherwise at the next verified stop. Answers carry `keystone.metrics.total_ms`, `time_to_response_ms` and `input_tokens` from engine usage, with no generated-text figure. `GET /v1/models` adds `keystone.api: "extractions"` and `keystone.field_types` in canonical order.

Resolve model aliases to explicit deployments. A deployment with several instances is served by all of its READY instances; the router selects among instances with open admission using its own in-flight counts and fresh host-reported engine load, and fails over to another instance only before upstream acceptance (ADR 0013). Preserve supported payloads, tool calls, structured-output parameters, reasoning fields, multimodal content, and stream events. Do not tokenize, rewrite prompts, silently substitute models, or execute client tools. Any model-name remapping in responses must be documented and limited.

Note (2026-09-24): Keystone relays tool calls but does not parse them; the engine does. A deployment serves `tool_choice: auto` (and SGLang any tool call) only when its engine is launched with its tool parser. For a known model family Keystone chooses the tool-call and reasoning parsers itself (ADR 0024); otherwise the deployment names them in `engine_config.<engine>.tool_call_parser` and `reasoning_parser`, or passes them in `extra_args`. Without one, the engine rejects the request or answers in plain text, and Keystone relays that answer. An engine's complete invalid-request answer (HTTP 400, 413 or 422 with a JSON body, or, before any output, a stream error event with one of those codes, which is how SGLang refuses a prompt longer than its KV pool) is completion evidence: the client receives the engine's status and message as `engine_rejected` and the request's lease closes. Every other engine error status stays uncertain (owner decision, 2026-09-24). *Amended 2026-10-17 (found live on host A: llama.cpp v0.7.0 answered inputs over its batch size with HTTP 500 and its complete JSON error, each answer left its lease uncertain, and after about 56 of them the deployment refused every request with 429 `queue_full`):* an engine's complete error answer, HTTP 5xx other than 503 with a JSON object body read in full within the same bounds as a rejection (or, before any output, a stream error event with such a code), is relayed to the client as HTTP 502 `engine_error` (in-band for a stream) with the engine's bounded message, not retryable, and is never offered to another instance. It does not prove the engine stopped, so the request stays charged as `cancelling` until the instance's adapter reports engine-wide quiescence, exactly as after a client hang-up (below). A host ingress relays such an answer with the engine's status as `engine_error`; its own failures (`inference_unavailable`) are not the engine's answer. A truncated, oversized, unreadable or non-JSON error body, and every 503 but a role's `shutting_down` refusal, stays uncertain.

Note (owner decision 2026-10-08): `cache_salt` is a supported chat request field. It partitions the engine's prefix cache, so requests reuse cached prefixes only with requests carrying the same salt; an operator gives each tenant its own. Its value is a non-empty string of at most 1024 bytes (otherwise `400 invalid_request`). The router does not forward it unchanged: it sends vLLM and SGLang the effective salt, the 64-character hexadecimal SHA-256 digest of a domain-separated encoding of the deployment's ID, the revision the serving launch runs and the caller's salt (ADR 0033 §5), which the engine also passes to LMCache. A request without `cache_salt` is sent without one and shares the deployment's cache with every other unsalted request. A salt partitions a cache; it authorizes nothing, and the caller is trusted. An engine that would ignore it (TensorFold), or a launch whose engine family is not recorded, would leave the requested isolation silently absent, so such a request is refused before anything reaches the engine with HTTP 400 and the closed code `cache_salt_unsupported` (in-band on a stream, like the other refusals decided before sending); its lease closes as not accepted. The same request without `cache_salt` is served.

Note (owner decision 2026-09-25): a request for a deployment an operator stopped (`stop deployment`, or `stop instance` on every instance) is refused at once with HTTP 409 and code `deployment_stopped`; the message says an operator stopped it and names `keystone start deployment <id>`. It is not queued and is not a capacity refusal: `insufficient_resources` remains for admission blocked by capacity. The error body keeps the router's shape.

Note (owner decision 2026-10-08): a request for a deployment whose activation is explicit (§6.5), while no instance serves and no transition is in progress, is refused at once with HTTP 409 and code `deployment_inactive`; the message says its activation is explicit and names `keystone start deployment <id>`. Nothing is queued, measured or switched. A request that arrives while an operator's start or wake runs waits for it as any request does; an operator's stop keeps `deployment_stopped`. Under a `max_pending_per_deployment` of 0 the same request is still 409 `deployment_inactive` (and an operator-stopped one 409 `deployment_stopped`), not 429 `queue_full`: no activation would start, so a retry would not help.

Note (owner decision 2026-10-08): a host's `resource_policy.queue.max_pending_per_deployment` may be 0, meaning no request waits in the router for that deployment. A request beyond the deployment's in-flight bound is refused at once with HTTP 429, code `queue_full`, `retryable: true` and `Retry-After`, the same answer a full queue gives. A request for a deployment that is not servable is refused the same way, and it still starts (or joins) the deployment's one activation, so a retry finds it servable; step 1's enqueue is skipped, steps 2 onward are unchanged. The in-flight bound is the deployment's declared `engine_config.max_concurrent_requests`, or 32 when unset, shared by all its instances and unchanged by a queue limit of 0 (#240); it applies to chat, decisions and embeddings, both standalone and remote. A load sample is a routing hint, never admission evidence, so the router does not take its bound from the engine's reported running limit; requests above the engine's own limit wait in the engine's queue, where the engine reports them. Live conditions are read at `GET /management/v1/metrics/load[?deployment=<id>]`: per deployment the router's in-flight requests and waiting requests with their bounds, and per instance the engine's running and waiting requests, the running limit (as the engine reports it, else as Keystone derives it, with its source), the router's in-flight requests on it, and the sample's time, age and freshness. A missing sample or gauge is shown as absent, never as zero.

Eviction is planned per host and per instance: B is served by an existing READY instance when one exists; otherwise the planner releases capacity only on the one host that will run B's instance, preferring instances whose deployment keeps serving elsewhere. Steps 3–5 below apply in full when the victim is its deployment's last READY instance (ADR 0013).

A request for B while A owns the pool follows:

1. Authenticate, validate the route and bounds, then enqueue B with a deadline.
2. Join one activation operation for B; simultaneous requests do not create duplicate wakes.
3. Close new admission to A according to fairness policy.
4. Drain accepted work at the router and ingress, then confirm engine quiescence through the adapter.
5. Park or stop A and verify release on all participating hosts.
6. Reserve the complete activation plan for B and launch/restore it.
7. Verify whole-group readiness and open the new generation's admission gate.
8. Dispatch and stream the queued requests with in-flight accounting until completion or confirmed cancellation.

The host ingress authenticates the router, permits only inference paths, validates the assignment generation, and refuses late/stale dispatch after its gate closes. It does not choose the model or maintain a second independent global scheduler. Engine management and arbitrary proxy paths are never exposed through it.

Keep the current model ready across short tool-call gaps. Once another group waits, use a bounded, non-resetting admission window, then drain; select the oldest waiting group and preserve per-group ordering. Effective waiting bounds also depend on explicit inference/drain deadlines. No permanent session pinning or prompt-based guessing of conversation boundaries.

Bound queues by requests and buffered bytes. Limit body size and memory retained by multimodal payloads. Do not buffer entire streaming responses. A waiting request gets no fake inference tokens or invented successful response. Client deadlines must include activation when appropriate.

Known request-deadline expiry after forwarding and before response headers
MUST return HTTP 504 `deadline_exceeded`, `retryable: false`, rather than
generic HTTP 500. This does not prove that backend work stopped. A chat
stream already opened with HTTP 200 MUST carry the typed deadline error
as an SSE error and MUST NOT send a success terminator. An already-started
embedding JSON body cannot change status or safely append an error object;
the connection ends incomplete. Queue expiry remains HTTP 429 `queue_full`;
activation waiting expiry remains HTTP 503 `unavailable`. These diagnostics
MUST NOT change deadline timing, cancellation, accounting or replay.

Enrolled-host ingress independently bounds the engine response head at
900 seconds. When that bound expires before the request deadline, ingress
returns 502 and, before client headers, the router reports HTTP 500
`engine_error` (`backend completion unverified`) with an uncertain lease,
not a typed deadline with a cancelling lease. An already-open chat stream
carries `engine_error` in an SSE event instead. This remains unchanged for
request deadlines above 900 seconds.

| Deadline stage | Regression coverage |
|---|---|
| Waiting behind requests, or waiting for activation; unchanged typed refusal. | T19: `request_queue`, `router_core` |
| Forwarded chat (collected or streaming), standalone and enrolled; typed deadline with retained charge. | T19: `router_core`, `stream_safety` |
| Forwarded embeddings and decisions; typed deadline before headers with unchanged cancellation evidence. | T19 T43 T47: `a_deadline_cut_is_read_to_its_end_and_settles_on_the_answer`, `a_decision_is_bounded_by_the_request_deadline` |
| Shared System One extraction deadline; retained charge. | T50: `an_extraction_deadline_is_typed_without_releasing_its_charge` |

Normal switches do not kill live requests. A drain timeout fails the switch by default; force termination is separately authorized. Client disconnect is not proof the engine stopped working. *Amended 2026-10-01 (owner decision):* when a client hangs up mid-stream, the router stops reading and closes the engine connection, which vLLM, SGLang and TensorFold treat as an abort. The request stays charged as `cancelling` until the instance's adapter reports engine-wide quiescence, observed after the hang-up: no running and no waiting requests (vLLM and SGLang from their metrics, TensorFold 0.6 from `/health` `requests_running: 0` and `busy: false`, TensorFold native from `/metrics` `requests_running` and `requests_waiting` both 0 (ADR 0039), llama.cpp from `/metrics` `requests_processing` and `requests_deferred` both 0). That report is the cancellation acknowledgement. Park, idle park and switch drains wait for `cancelling` requests as for in-flight ones, and an engine that never reaches quiescence keeps the charge. *Amended 2026-10-02 (found live):* a stream or collected response the router cuts for missing its request deadline or its stream idle bound is cancelled the same way, since the cut closes the engine connection, and its request is `cancelling` too. *Amended 2026-10-17 (found live):* so is a request the engine answered with a complete error (HTTP 5xx other than 503, see the note of 2026-09-24 above). A chunk that only opens the reply (it names the assistant role and carries nothing else) is relayed but is not backend progress: until the first output the request deadline bounds the request, so a long prefill is not cut by the idle bound. TensorFold 0.6.1 and 0.6.2 send that chunk before they prefill, and they notice a closed connection only after the prefill ends. Retain conservative accounting until cancellation acknowledgement, completion observation, or controlled cleanup. Never replay partially streamed inference or silently retry after uncertain backend acceptance.

*Amended 2026-10-21 by [ADR 0031](design/adr/0031-custom-engines.md) §6 (owner decision 2026-10-20):* On an engine that reports no idle signal (a custom engine without `idle`, ADR 0031 §6), a `cancelling` request settles only on the verified exit of its instance at the next stop or restart, and park, idle park and switch drains do not wait for it; its charge and the instance's reservation are kept until that exit is verified. A cancelled request has no client left to answer, so the rule against killing live requests is not touched, and the router still releases its in-flight slot. A custom engine whose manifest states `idle` reports quiescence from that signal: a path on the engine's own loopback port, read with the engine key when there is one, whose named Prometheus gauges (summed over their labels) or named JSON fields must each be present and 0 (or `false`) in a reading taken after the hang-up; a missing, malformed, unreachable or non-200 reading is unknown, never idle. `keystone status deployment` shows each instance's cancelling count and whether it settles on the idle signal or at the next stop or restart.

*Amended 2026-10-22 ([ADR 0032](design/adr/0032-cancelled-request-settlement.md) §7, owner decision 7 of 2026-10-21):* when requests that settle only at the next stop (on an engine with no idle signal, or cancelled before the engine answered them) are a deployment's only open requests and fill its limit, Keystone restarts each instance holding them, and journals the restart (`instance_restarted_for_held_requests`, naming the deployment, the instance and the number of requests it settles); the restart's verified exit settles them, and a stop that cannot verify the exit keeps their charges and the instance's reservation. The trigger is that count reaching the limit, never a timer; an open uncertain request keeps it from triggering, and an instance already stopping or restarting is not asked again. No live request is cut, since there is none; requests waiting for a place wait through the restart as through an activation.

*Amended 2026-10-21 ([ADR 0032](design/adr/0032-cancelled-request-settlement.md), owner decision 6 of 2026-10-21):* the engine's idle reading settles a `cancelling` request only if the engine answered that request before it was cancelled. A streamed or collected chat request was answered once Keystone read, from the engine, an event that is backend progress (a content, reasoning, tool-call or finish chunk); response headers and a chunk that only opens the reply are not an answer. A complete engine error answer (an HTTP 5xx other than 503 with a JSON object body, amended 2026-10-17 above) is the engine's whole answer to the request, so it counts as answered: the engine's HTTP layer had the request and finished with it. A request cancelled before it was answered, whether by a client hang-up, a deadline cut or a stream idle cut, and so every collected request or decision cut before its answer arrived, settles only on the verified exit of its instance at the next stop or restart, as on an engine that reports no idle signal (ADR 0031 §6, above): no quiescence question is asked about it, stop, idle stop and switch drains do not wait for it, an idle park or a switch releases the instance by a stop rather than a park (§9.2: it is unknown work), and an operator's park, which drains every recorded request first, does not proceed while it remains. Its charge and the instance's reservation are kept until that exit is verified. The same rule holds for an instance on a host, whose idle reading is the host's load report. `keystone status deployment` shows, per instance, how many cancelling requests settle on the idle signal and how many at the next stop or restart (`requests.settle_when_idle` and `requests.settle_at_stop`). Why: an idle reading taken after a cancellation does not show that a request the engine never answered cannot still reach its scheduler. In the pinned engines' source (read 2026-10-21, not reproduced live): vLLM 0.31.0 and 0.32.0 send no abort for a request cancelled while it is being added to the engine core (`v1/engine/async_llm.py`: `generate` assigns the output queue only once `add_request` returns), and the gauges Keystone reads are published scheduler statistics; SGLang 0.5.22 tokenizes and dispatches a request with no disconnect check in between (`managers/tokenizer_manager.py`), and the waiting gauge Keystone reads leaves out the grammar queue; llama.cpp b11669 (the v0.7.0 build) tokenizes and posts tasks with no connection check, counts neither its primary task queue nor that earlier work, and answers `/metrics` through a task posted at the front of the queue, ahead of inference tasks already queued (`tools/server/server-context.cpp`, `server-queue.cpp`); TensorFold 0.6.6 (CUDA) checks for a disconnect before it counts the request in `/health`, so a reading can fall between the check and the count, and it sends the chunk that only opens the reply before it counts the request. A request that produced output had reached the engine's scheduler, so a reading after its cancellation does show it gone. A cancellation recorded before this amendment reads as not answered; an upgrade restarts the role, which leaves every lease of the previous session uncertain, so such a lease is settled as any retired lease is, by the retired-lease quiescence path or by controlled cleanup.

*Amended 2026-10-21 (owner decision of 2026-10-21, for 0.1.7):* a non-streamed request, a collected chat completion or any decision at `/v1/systemone`, whose client disconnects is cancelled as a stream is: the router drops its engine request, which closes the engine connection, and the request is `cancelling`, settled by the amendment above (a collected chat request answered before the disconnect settles on the engine's idle reading; one cut before its answer, and every decision, settles only on its instance's verified stop). Before this amendment such a request ran on to its end and its completion closed its lease. The forward still runs on a task of its own, so a dropped handler never leaves a request counted forever: that task settles the lease whatever happens to the client. An engine answer observed whole before the disconnect is seen closes the lease completed, as does one the client leaves after (the note of 2026-10-18 below). A request whose client is gone before it was sent to an instance is closed as not accepted and offered to no other instance. A host's ingress runs its engine request inside the forwarded request and its relayed body, so when the router's connection to it goes away, the ingress closes its engine connection too, before the engine's response head as after. SGLang's per-request abort ([ADR 0032](design/adr/0032-cancelled-request-settlement.md)) is a separate change.

*Amended 2026-10-22 ([ADR 0032](design/adr/0032-cancelled-request-settlement.md), owner decisions 1–5 of 2026-10-21):* on an SGLang engine with the capability (ADR 0032: SGLang 0.5.22 with one tokenizer worker), a chat request cancelled by a client hang-up, a request deadline cut or a stream idle cut is aborted by Keystone's request ID while the router keeps reading its response, and settles when that response ends with its final output read whole within the stream idle bound counted from the abort; otherwise it settles as above. Every chat request Keystone sends on such a launch carries Keystone's request ID as SGLang's `rid` (a caller's `rid` is still refused), and the engine's answer `id`, which is that ID, is kept. The request stays `cancelling` and charged meanwhile, and the cut client gets its answer first, as before; what the router reads after the cut reaches nobody. The abort is `POST /abort_request` on the engine's own loopback port with the launch's key: on the router's machine through the adapter, on a host through the agent's abort operation, never through the ingress or the router. Its answer is not evidence; the settlement's receipt names the evidence, the engine finishing that request after it was asked to abort it. Decisions keep the rule above: SGLang's `/v1/systemone` takes no request ID. An engine's complete error answer has no response left to read and keeps the rule above.

Management operations are durable; queued inference bodies and open streams are not promised to survive a server crash. Requests may fail during a router/server outage. Do not imply that a durable deployment ID makes inference exactly-once or resumable.

Note (owner decision 2026-10-18): a completed request's answer reaches the client before its lease close is committed: the whole collected answer, or a stream's last lines through `[DONE]`. The close follows on the same completion evidence, and the request's in-flight slot is released only once the close is written, so a client's next request can briefly find the previous one still counted against the deployment's bound. A crash between the answer and the commit leaves the lease charged until the quiescence path settles it. On a standalone role, whose engines all run on its own machine, request-lease grants and closes are committed with SQLite `synchronous=NORMAL`: a process crash loses none of them, and an OS crash or power loss that loses the last ones also ends the engine work they account for. Every other write, and every request-lease write on a server with remote hosts, is on disk before it is reported written.

Note (owner decision 2026-10-19): request IDs. A request to `POST /v1/chat/completions` or `POST /v1/systemone` may carry one `X-Request-Id`, the caller's own ID: 1 to 128 bytes of printable ASCII with no space or control character. Any other value, or more than one header, is refused with HTTP 400 `invalid_request` naming the header, after authentication and before the body is read. A well-formed ID is echoed as `X-Request-Id` on the answer, success or error, a stream's response headers included. It is a header Keystone consumes: it is never sent to a host's ingress or an engine, it appears in Keystone's own role logs for the request (`router_selection`, `router_failover`, a lease close that could not be written) and nowhere else, and it is never written to the ledger or to an event. Every answer of those endpoints, success or error, carries `X-Keystone-Request-Id`, Keystone's ID for the request: the ID of the first request lease granted for it (a request offered to another instance after a refusal before acceptance keeps its first lease's ID; its later leases are logged under it). A request refused before any lease was granted (authentication, validation, an unknown model, a full queue, a refused lease) gets a fresh ULID, so every answer carries one. The same role logs carry it as `keystone_request_id`, beside `caller_request_id` when the caller sent one. Both IDs are set by the router on the client's answer, so a request served through a host's ingress carries them the same; an engine's own response headers never reach the client. The ledger and its events (`request_cancellation_acknowledged` included) keep only Keystone's identifiers. *Amended 2026-10-22 ([ADR 0032](design/adr/0032-cancelled-request-settlement.md), owner decision 2):* Keystone's request ID (never the caller's) is sent to a host's ingress, which sets it as SGLang's `rid` (ADR 0032) and sends it to the engine in no other form; on an SGLang launch with the capability the answer's `id` is that ID.

*Amended by [ADR 0037](design/adr/0037-opentelemetry-trace-context.md) §§1–3, 9, 10 (owner decisions 2026-10-27):* trace context. With `observability.tracing.endpoint` unset (the default) the router reads no trace header and records nothing. With it set, the router reads the W3C `traceparent` and `tracestate` on `POST /v1/chat/completions` and `POST /v1/systemone` after authentication and before the body is read; a request that fails authentication gets no span. A malformed `traceparent`, or more than one, is ignored (a new trace starts and `tracestate` is not read); `tracestate` is read only beside a valid `traceparent`, repeated headers are joined, and a value over 512 bytes or 32 members or not parseable is dropped. A request is never refused for its trace headers. `caller_context` (`parent` by default, `link`, `ignore`) decides what a valid caller context becomes. The router records the spans of ADR 0037 §3 (`keystone.request`, `keystone.admission`, `keystone.activation_wait`, `keystone.queue_wait`, `keystone.dispatch` and `keystone.forward` per attempt, `keystone.settle`, possibly after the request span ended), with only the attributes of ADR 0037 §5: never a body, the caller's `model` string, `cache_salt`, the caller's `X-Request-Id`, a key, the client's address or an engine's error text. An activation is its own trace, linked from each joined request's `keystone.activation_wait` and recorded at every sampling ratio. Sampling is parent-based with the root ratio `sample_ratio` (1.0 by default); an unsampled request still propagates its context with the flag clear. `X-Keystone-Request-Id` is the span attribute `keystone.request_id`; the trace ID is not derived from it. The caller's trace headers are replaced, never relayed: the router sends its own `traceparent` (its forward span as parent) and the caller's `tracestate` only to a host that declares `trace_context`, and to a local engine only on a launch with engine tracing. No trace header is returned on the answer.

Note (owner decision 2026-10-19): a decision's answer carries `keystone.metrics` as a chat answer does, with the figures that describe a decision, each labelled with its source: `total_ms` (router: from receiving the request to the whole answer, waiting and activation included), `time_to_response_ms` (router: from sending the request to the engine to the whole answer), `queue_ms`, `prefill_ms` and `cached_tokens` when the engine reported them (read as for chat), and `input_tokens` (engine: the answer's `usage.input_tokens`). A figure nobody measured is absent, never zero; time to first token and decode speed are not reported for decisions.

Note (2026-10-27, [ADR 0036](design/adr/0036-embeddings.md) §§3, 4, 9, owner decisions of 2026-10-27): the inference surface also includes non-streaming `POST /v1/embeddings` for deployments with `api: embeddings`. It shares the chat endpoint's API key, body bound, lookup by `model`, `X-Request-Id` handling (note of 2026-10-19), waiting, activation, admission, instance selection, failover before acceptance and request lease. A chat or decisions deployment refuses it, and an embeddings deployment refuses the other two endpoints, each with HTTP 400 `api_mismatch` naming the endpoint to use, before any activation; `GET /v1/models` gives such a deployment `keystone.api` `embeddings`. Its request has OpenAI's closed contract: `model` (a non-empty string); `input` (required: a non-empty string, an array of 1 to 2048 non-empty strings, a non-empty array of token IDs, or an array of 1 to 2048 non-empty arrays of token IDs, a token ID being an integer from 0 to 2³¹−1, never mixed); `encoding_format` (`float`, the default, or `base64`); `dimensions` (a positive integer); and `user` (a string). Any other field, `stream` and `cache_salt` included, is refused with HTTP 400 `invalid_request` naming it, before anything reaches an engine. On llama.cpp, which ignores `dimensions`, a `dimensions` other than the instance's native dimension (§6.1) is refused with HTTP 400 `invalid_request`. The router does not tokenize, truncate, normalize or batch. The request is forwarded as one JSON body with `model` replaced by the served name; Keystone's request ID is not sent to the engine on any engine. The answer has no size limit: on HTTP 200 it is streamed to the client as its bytes arrive, without `Content-Length`, through an incremental parser that holds only its own bounded state and checks one fixed shape (a top-level object with `object`, `data`, `model` and `usage`; each `data` entry with `object`, `index` and `embedding`; an index from 0 to n−1 seen once; a `float` embedding of finite numbers, all of one length and of `dimensions` when it was asked; a `base64` embedding that decodes to a whole number of 4-byte values, the same for every entry; non-negative integer token counts in `usage`), and replaces `model` with the public name on the way whether it comes before or after `data`; other members pass unchanged. The answer is completion when it has ended, `object` is `"list"`, `data` held one entry per input, and every check passed; only then does the router write `keystone.metrics` and the top-level closing brace. An engine 400, 413 or 422 with a complete JSON body is `engine_rejected`. Any other end is uncertain and never replayed; when part of the answer already reached the client, the router stops relaying and ends the response without the closing brace, so the client, which has HTTP 200, receives an incomplete JSON body. A cut embedding request (a client hang-up, a deadline, an idle or delivery bound) is not dropped: the router keeps the engine connection open, reads and checks the answer to its end relaying nothing more, the lease is `cancelling` meanwhile, and a complete answer settles it, releasing its place and charge; a complete engine error answer settles on the engine's idle reading; a cut request whose answer never completes settles at its instance's next verified stop, under ADR 0032 §7's restart for held requests. The answer's `keystone.metrics` holds `total_ms` and `time_to_response_ms` (router), `input_tokens` (engine: `usage.prompt_tokens`, when sent) and `inputs` (router: the number of inputs); a figure nobody measured is absent, and time to first token, decode speed, `queue_ms`, `prefill_ms` and `cached_tokens` are not reported for embeddings.

## 11. Multi-node groups and failure coordination

Use an agent on every host directly supervised by Keystone. Only the API-facing group member needs ingress. The group may expose one inference endpoint while owning workers on both Sparks. vLLM's documented native multi-node topology includes an API-facing node and headless workers [S10]. Keystone manages the deployment; the engine implements distributed inference.

Worker agents exist to start missing processes, observe exits, account for local resources, reconcile orphans, and clean up after head failure. They are not inference routers or tensor relays. A head-only integration is allowed only when an explicitly supported external supervisor provides equivalent remote ownership guarantees; it is not the default bare-metal topology.

A group launch plan specifies member identities, exact runtime fingerprints, devices, model paths, local ports, private peer addresses, rank roles, and rendezvous data. Validate all hosts before evicting current work where possible. Coordinate required rank startup; do not wait for the head to become fully ready before starting workers it needs.

Reserve all members before launching. Concurrent group plans must not deadlock through partial device acquisition. Failed launches use compensating cleanup: do not claim a cross-host atomic transaction, and do not report release until all relevant owners are accounted for.

A designated lead agent invokes each engine-level collective operation through the appropriate control endpoint. Other agents perform local supervision and report evidence; do not issue the same collective independently per rank. Readiness, parking, and restoration cover all required workers and drafters.

If one member fails, coordinate recovery according to the engine recipe; otherwise restart the full group. Autonomous rank replacement is not assumed safe. A disconnected worker can still be consuming memory; lease expiry never makes it free. Keep reservations quarantined until reconnection/reconciliation or explicit fencing establishes cleanup.

> **Amended by [ADR 0028](design/adr/0028-multi-node-engine-groups.md)** (owner decisions 2026-09-25 and 2026-10-05).

Groups run on named hosts in rank order, the first host being the head (the only member that serves HTTP), for vLLM, SGLang and TensorFold. Each member is reserved and settles on its own host's evidence only; the group is READY on the head's readiness check (this supersedes the clause above that readiness covers all required workers, for groups), and a post-wake canary guards deep park and wake (ADR 0028 §5, §9, §11, §12).

> **Amended by [ADR 0035](design/adr/0035-multi-gpu-one-host.md)** (owner decisions 2026-10-25).

A model on several GPUs of one host is one single-host launch, not a group: no group plan, no peer address or rendezvous port, and the loopback pin applies. Its rank processes, named at readiness from per-GPU readings, are engine processes: one rank's exit fails and stops the whole instance (`engine_rank_exited`), and nothing is released before every recorded process is proven gone. A rank stuck in a collective is caught by ADR 0028 §11's stall rule, which covers every instance with N > 1 (`tp_stalled`). Every such launch runs ADR 0031 §7's listener check after readiness and at every re-proof (`engine_listener_exposed`); its collective listeners stay on loopback and are unauthenticated, which status states as `collectives: loopback`. A host without the `local_tensor_parallel` capability receives no such launch.

## 12. KV-cache integration and data lifetime

Model parking reduces inactive weight residency. Persistent KV caching can preserve reusable computation. Neither promises that every live block, active attention state, or entire conversation survives a switch.

vLLM documents hierarchical offloading connectors and filesystem storage [S6]. SGLang HiCache documents private per-instance device/host tiers and an external sharing tier [S11]. Cache selection is per deployment and exact build. A path called a cache pool does not enable or convert an engine integration.

Keystone retains cache configuration and namespaces, accounts for all owners, starts/stops explicitly owned cache services, and coordinates supported persistence barriers. Engines/connectors serialize, retrieve, index, and evict blocks. Cross-engine KV conversion is outside scope.

Namespace isolation includes model/checkpoint revision, engine/layout, quantization, tokenizer/template effects, parallelism/rank, and security domain. Conservatively isolate by deployment until reuse is verified. Public model aliases must not collapse incompatible caches. Secret-bearing prompts and KV are sensitive even when text is not logged.

Persistent local caches need per-writer quotas and a filesystem-wide free-space reserve. Retention after stop/delete is explicit and visible; no silent data deletion. Shared services need reference counts or equivalent ownership protections so parking one client does not stop another client's cache.

A `reclaimable` flag authorizes a policy, not arbitrary deletion. Invoke validated eviction or stop an owned cache process, then verify its releases. If a backend exposes no persistence barrier, report best-effort retention. Cache misses/corruption cause safe misses or failure according to policy, never reuse of invalid state.

*Amended 2026-10-22 by [ADR 0033](design/adr/0033-lmcache.md) (owner decision 2026-10-21):* LMCache 0.5.6 and later 0.5.x releases are integrated in multiprocess server mode only, host RAM tier only, one private loopback server per instance, on by default for supported engines (ADR 0033). It holds request-derived KV in RAM while its model runs or is parked, and nothing on disk; a host's `lmcache: off` or `retention: zero` keeps it off. Zero data retention (`retention: zero`, host or deployment) also keeps engine logs in memory and starts engine and LMCache processes with core dumps off; it does not cover the engine's own prefix and KV cache in GPU memory.

## 13. Control protocol, supervision, and recovery

### 13.1 Remote management contract

Suggested operation families: enroll, connect/report inventory, prepare local plan, launch local member, close/open ingress gate, inspect, execute designated group control, terminate owned member, cancel supported work (ADR 0032: the agent aborts one SGLang request by Keystone's request ID on the engine's loopback port), and report/replay operation results. These are conceptual contracts, not frozen protobuf messages.

Commands carry host/deployment identity, assignment generation, operation ID, profile fingerprint, expected state, deadline, and permitted resource plan. Agents persist accepted operation state and relevant ownership before acknowledging effects. At-least-once delivery must not lead to duplicate launches; replay known results and reconcile ambiguous in-progress actions. Results include evidence and errors, not just a boolean success.

The agent enforces monotonic assignments, authorized server identity, and one local resource registry lock. It rejects stale commands, incompatible protocol/schema versions, and unapproved profiles. Reconnection carries inventory and resumable operation history with bounded retention; do not place inference bodies in that journal.

> **Amended by [ADR 0017](design/adr/0017-version-skew-and-capability-gating.md)** (owner decision 2026-09-24).

Release compatibility within the session protocol is a SemVer skew policy. The host reports its release version on connect (strict SemVer; a missing or unparseable version counts as incompatible). Patch, pre-release and build-metadata differences on the server's `major.minor` line are fully compatible. A host one minor release behind the server, on the same major, is supported, with an upgrade recommended. A host older than that, or on another major, is connected **drain-only**: the server may still stop, drain, revoke, terminate, probe and inspect what it owns there, and MUST NOT place, start, wake, park, digest or materialize anything on it; status and host listings show `upgrade_required` with the reason. A host newer than the server (any minor or major ahead) MUST be refused with a clear "upgrade the server first"; the host logs it and reconnects with backoff. Upgrade order is the server first, then hosts one at a time. For 0.x as for later releases, a change affecting the protocol or durable state ships only in a minor or major release; a patch release never changes the protocol.

Every protocol feature added after the protocol version 2 baseline is a named capability the host declares on connect. The server MUST NOT send a field or action a host did not declare; it refuses that operation for that host, before anything is sent, with the typed reason `host_capability_missing:<name>` (or `host_upgrade_required` for a drain-only host), and placement excludes a host lacking a capability every launch needs. Absent additive fields encode exactly as before, so journaled command digests stay verifiable.

*Amended by [ADR 0037](design/adr/0037-opentelemetry-trace-context.md) §6:* a host declares the capability `trace_context`. Only to such a host does the router send `traceparent` and `tracestate` with an ingress forward; the ingress reads them only on a request it authenticated as the router's, ignores malformed ones, records `keystone.ingress` when the host has a tracing endpoint and otherwise passes the router's context on unchanged, and sends them to the engine only on a launch with engine tracing. The lifecycle command envelope carries an additive `trace_parent` (the active activation step's `traceparent`; empty for none) outside the journaled command payload and its digest, so journaled digests and replay are unchanged; a command replayed after a restart carries none. A host with an endpoint records `keystone.host.launch`, `keystone.host.wake`, `keystone.host.park`, `keystone.host.stop` and `keystone.host.verify_release` as children of that context, and reports its tracing status (on, endpoint, spans dropped, last export error) on its periodic report.

### 13.2 Process and controller failures

Track PID plus start identity, process-tree/service/container handles, deployment generation, and ownership record. Never kill by executable name or adopt whatever occupies a port. Detect PID reuse. Foreground wrappers and process groups are a baseline; complete isolation/cleanup capabilities must be explicit for the chosen platform.

On server restart, reconcile desired state with agents before dispatch. On agent restart, inspect owned handles, verify current generations, and reconcile resources before accepting new transitions. On control-channel loss, preserve ownership, freeze new unsupervised transitions, and let existing work finish where the serving path remains available. Server/router failure may still break streams.

On wake failure, keep admission closed. A bounded clean-restart fallback is allowed after verified cleanup and before inference dispatch. Repeated failures exhaust the deployment's attempt budget and leave it terminal `Failed` with its own admission closed (ADR 0011 decision 5). On park failure, safely stop the owned group after drain if policy allows. Unexpected memory growth blocks new admission; no blind activation of the next model.

> **Amended by [ADR 0027](design/adr/0027-engine-processes-and-helpers.md)** (owner decision 2026-10-03).

A launch's recorded group names the engine's own processes (the `api` process and the processes it started itself, `worker-N`) apart from helpers (`helper-N`: processes those started in turn, such as a compile worker pool). Only an engine process gone while Ready is an engine exit, and a later proof that the recorded engine still runs needs every recorded engine process and no other engine process. Helpers stay owned: cleanup terminates them and proves them gone before anything is released.

Controller command generations are not a substitute for physical fencing. Initial scope is one active controller with persistent state and local locking, not active-active failover. An agent cannot switch to another controller identity just because it has a similar hostname.

### 13.3 Local authority and security

Every engine Keystone launches starts with its model-hub offline switches set:
`HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1` for vLLM, SGLang, TensorFold
0.6 (Python) and custom engines; `HF_HUB_OFFLINE=1` for native TensorFold; and
`--offline` for llama.cpp. Profiles and deployments MUST NOT override these
names. This is a library offline mode for already complete sources, not a
network boundary.

Because vLLM and SGLang cannot fetch what a local source lacks, the owning
host MUST refuse a vLLM or SGLang launch whose model directory holds no config
file or no tokenizer vocabulary file, and one whose draft model directory
holds no config file. The refusal MUST come before the launch is accepted,
journaled or started, on every path that starts these engines (a host agent's
single launch, each member of a group, and the standalone role's embedded
host), and MUST be terminal evidence that nothing happened, never an
unresolved effect. It carries one closed code that names what is missing and
never a path or a value: `source_incomplete:config`,
`source_incomplete:tokenizer` or `source_incomplete:draft_config`. vLLM's
`--tokenizer` and `--hf-config-path` arguments lift the corresponding
requirement; an argument that names an absolute path on the host is checked
in its place, and is refused with the same code when the path is missing or
is a directory without the file. Only a model path that is an existing
directory is checked. A
host MUST NOT send these codes to a server that has not advertised
`source_incomplete` (ADR 0017); it refuses with the baseline category instead
and names the missing part in its own log.

Run agents with the least privilege needed for their approved processes. Arbitrary privileged shell execution, automatic container-socket exposure, or unrestricted path access is not part of the management API. Host profiles authorize execution; deployment operators may only select them and use permitted overrides. Inference clients have neither permission.

Allowlist normalized methods and paths, strip/replace internal routing headers, verify trusted upstream destinations, bound resource-amplifying requests, and prevent public access to administrative RPCs. Remote control and ingress use distinct authenticated identities/roles; do not pass end-user API secrets to unrelated upstream services. Local-only does not mean unauthenticated by default.

Protect credentials, journals, checkpoint permissions, and sensitive cache directories. Keystone's own runtime helper files (the runtime directory, its modules and the protected entry) and the directories on the way to them MUST be owned by root or the service user, never writable by other, and writable by group only through the owning user's private group; a group whose membership cannot be established is refused (owner decisions 2026-09-22 and 2026-09-23). Keystone's private state (identity, credentials, lock files, observation sockets) admits no group write at all. Engine installation files are governed by §8.1, not by this rule. *Amended 2026-09-25 (owner decision):* an engine's environment is closed. Its PATH is the installation's own `bin`, then fixed system directories, never the caller's shell PATH. A runtime profile may name a host-approved CUDA toolkit root, `cuda_home`, approved like `executable`. The host administrator writes it, or `keystone engine add` detects it from `CUDA_HOME`, else from `/usr/local/cuda` when it holds `bin/nvcc`; standalone environment installations take `KEYSTONE_CUDA_HOME`. When `cuda_home` is set, Keystone puts `<cuda_home>/bin` right after the installation's `bin` and sets `CUDA_HOME`; without it the PATH stays minimal. Keystone also bounds JIT compile parallelism in the engine environment. It sets `MAX_JOBS` to `clamp(floor((availability at launch − pool Ready charge − free reserve) / 11 GiB), 1, CPU count)` and `FLASHINFER_NVCC_THREADS` to 1. A profile's `env` may override either one with a positive integer, and the host log records the chosen value at every launch with the figures behind it. *Amended 2026-12-02:* availability is the host-memory reading of §7.2 (cgroup-v2 bounds included). The pool Ready charge sums the deployment's Ready-phase allocations on the host-RAM pool: the `unified` domains on a unified-memory machine, or the single `distinct` system domain on a discrete-GPU machine. Device-memory allocations do not consume the compilers' host-RAM budget. The free reserve is that pool's `free_reserve` from the current standalone host policy, not the deployment's frozen policy snapshot; an enrolled host uses its approved host document. The per-job budget is 11 GiB (it was 8 GiB; jobs were measured at up to 9.9 GiB on 2026-12-02). When availability or the reserve is unknown the result is 1, and it is never below 1, so with little memory one job still runs and can itself take about 10 GiB. Memory already promised to other starts on the same pool but not yet resident is not subtracted: the host's other-start accounting is not plumbed into this launch layer. Do not run concurrent cold builds on one pool. Kernel compilation counts against the Initialize window; a lower job count can make a first build exceed that window, and the start fails at the deadline. Operators may raise `timeouts.initialize` or use `--initialize-timeout`, with a `request_deadline` that permits the longer window. Already compiled kernels may remain cached for the next start; reuse is not guaranteed. A `MAX_JOBS` in the resolved engine env (ADR 0028 §2.1) wins and bypasses the automatic memory budget; set it explicitly only when the host is known idle and enough memory remains for the pool Ready charge, reserve and build jobs. Do not log prompts by default. Record lifecycle commands and failures with secrets redacted. An explicit local development flag, `start standalone --debug-engine-logs`, may retain full native engine output in private owner-only log files. It defaults off, is not persisted, and does not relax launch or plugin checks. Raw development logs may contain secrets and MUST NOT be included in management responses or lifecycle journals. Revocation closes control sessions and prevents new work; terminating existing workloads on revocation follows explicit administrative policy.

> **Amended by [ADR 0019](design/adr/0019-discrete-gpu-and-network-endpoint.md)** (owner decision 2026-09-25).

The inference listener may be reachable from the network. It requires the API key by default; turning the key off (`authentication: none`, `--no-inference-auth` or `KEYSTONE_INFERENCE_AUTH=none`) prints a warning at start when the bind is not loopback, and there is no constant or fallback key. The router's allowlists, header stripping and amplification bounds apply on every bind. The management listener, engine listeners and the key-guard protections keep their loopback rules.

With authentication enabled, the router compares SHA-256 fingerprints in constant time against its in-memory table, not the database. The role commits and publishes changes before answering. At most 16 active keys exist. The initial `default` key is imported once from the protected credentials file, without rewriting it. No client secret reaches a host. Neither a management token nor a desktop permission authorizes inference.

*Amended by [ADR 0037](design/adr/0037-opentelemetry-trace-context.md) §§6–8:* `traceparent` and `tracestate` join the internal headers Keystone strips and replaces: a caller's are read after authentication and never forwarded as sent. Engine tracing exports only to a loopback endpoint (`localhost`, `127.0.0.0/8` or `::1`); `engines: on` with any other endpoint refuses the host's start. A role's own export uses OTLP over HTTP with protobuf encoding, ignores `OTEL_*` variables in its environment, and reads collector headers from `observability.tracing.headers_file`, a regular file owned by the service user with no group or other permission bits, whose values are never logged or shown; an `http://` endpoint off loopback prints a warning at start.

> **Amended 2026-10-08 (owner decision).**

Every engine's output is kept at the engine's default level in its launch's private owner-only log, written through a redacting writer: the launch's own credentials (engine and admin keys, observation credentials, secret-named environment values) are replaced by value, and URL credentials, URL query strings and fragments (presigned URLs), secret-named assignments, Hugging Face tokens, bearer values and long credential-shaped runs by rule. The log rotates at a fixed size, so each launch's log is bounded. Request logging stays off for every engine, so prompts and completions are not logged by default. An authenticated management read returns a bounded, redacted tail of one instance's engine log. A log written under `--debug-engine-logs` is raw development output and is never served.

> **Amended by [ADR 0040](design/adr/0040-web-ui.md)** (owner decisions 2026-10-27).

A management API now introduces programs: a signed-in browser session may add or change a custom engine on a host, confirmed by the profile name over a server-enforced digest of a preview (`confirmation_stale` on any difference), with the CLI's terminal confirmation kept (ADR 0040 §11). Accepted risk: anyone holding a session who can reach the management bind can run any program as the Keystone user, on a server on every enrolled host.

## 14. Action-first CLI and interfaces

Canonical grammar: `keystone <action> <resource> [identifier] [options]`.

`keystone inference keys create NAME [--key-file PATH]`, `list` and `revoke NAME_OR_ID` manage keys on the running role. The web UI and a desktop permission with `manage` use the same no-store management routes (ADR 0050 §§2–5). `read` and `operate` cannot list keys. A new secret is returned only at creation. The last key cannot be revoked.

The short forms `keystone pi`, `keystone omp`, and `keystone opencode` are explicit exceptions to action-first grammar ([ADR 0052](design/adr/0052-harness-setup.md)). They configure the calling user's provider, not a role or a model. Set-up MUST use a separate named inference key for each registration when authentication is on. Neither a management token nor a shared inference key may be substituted. Status is local; refresh and removal are explicit. Conflicting edits require consent and a private backup before replacement.

```bash
# Role startup is local and foregrounded.
keystone start server --config server.yaml
keystone start host --config host.yaml
keystone start standalone --config standalone.yaml

# Initialize / enroll.
keystone init server --output server.yaml
keystone init host --output host.yaml
keystone invite host --name host-a --output host-a.join
keystone join host --join-file host-a.join --config host.yaml

# Inventory and preparation.
keystone list hosts
keystone inspect host host-a
keystone doctor host host-a

# Submit and observe deployment intent.
keystone deploy model --file deployment.yaml
keystone deploy model --file deployment.yaml --activate --wait
keystone status deployment dep_example
keystone status deployment dep_example --watch
keystone inspect deployment dep_example --effective-config
keystone desktop status
keystone desktop status --json
keystone desktop status --watch --json
keystone desktop status --watch --json --after CURSOR
keystone desktop authorize --scope read --name desktop-panel --token-file /private/desktop.token
keystone desktop grants
keystone desktop revoke desktop-panel
keystone desktop revoke --all
keystone desktop status --address 127.0.0.1:7443 --token-file /private/desktop.token --json
keystone desktop status --address 127.0.0.1:7443 --token-fd 3 --watch --json

# Lifecycle actions go through the same control-plane rules.
keystone start deployment dep_example
keystone park deployment dep_example
keystone stop deployment dep_example
keystone preinitialize deployment dep_example
keystone delete deployment dep_example
keystone delete deployment dep_example --stop

# Configuration operations.
keystone validate config --file host.yaml
keystone inspect config --role host --effective
keystone preflight --state-dir /home/me/.local/state/keystone --role standalone --json

# Inspect advisory drafter evidence and generate validated intent locally (ADR 0042).
keystone show drafters --file drafters.yaml
keystone validate drafters --file drafters.yaml
keystone compare drafters --file drafters.yaml [--scope scope.yaml]
keystone generate deployment --catalog drafters.yaml --entry ENTRY --host policy.yaml

# Reclaim materialized model sources no deployment references (ADR 0008).
keystone prune sources --host-config host.yaml --apply

# Register runtime profiles from an engine already installed (ADR 0018).
keystone engine detect [--path DIR]
keystone engine add [PATH] [--name NAME] [--deep-park enabled|disabled] [--drift warn|refuse]
keystone engine list
keystone engine remove NAME [--drain] [--yes]
keystone engine flags vllm|sglang|tensorfold|llamacpp [--version V]
keystone list engines --config server.yaml

# Prepare an engine as a separately confirmed durable job (ADR 0044).
keystone engine install --file engine.yaml [--host HOST]
keystone engine install --file engine.yaml [--host HOST] --confirm DIGEST [--yes]
keystone engine install status OPERATION [--host HOST]
keystone engine install cancel OPERATION [--host HOST]
keystone engine installs [--host HOST]
keystone engine uninstall INSTALL_ID [--host HOST]
keystone engine uninstall INSTALL_ID [--host HOST] --confirm DIGEST [--yes]
```

`start host` starts the local agent, not a remote machine or power-on action. A client-only installation selects a server context and credential reference. Do not mix action-first commands with the previous `keystone server run` grammar in user documentation.

The local `preflight` command (issue #360) MUST inspect standalone or server
state without creating or modifying contents, entries, permissions, ownership,
modification times, SQLite sidecars or temporary files in the state tree or
its parents. Data reads MUST request no-atime access. A non-owner denial of
`O_NOATIME` MAY fall back to ordinary read-only access only with an explicit
per-path access-time exception in the report; all other guarantees remain.
It MUST reuse startup's pure path, creation/repair and store-compatibility
decisions, preserve the distinct newer-store and incompatible-lineage
explanations, and report pending migrations without applying them. Controller
ownership MUST be observed through Linux `/proc/locks`, never by acquiring
or probing the advisory lock.

A cleanly closed WAL-mode store with absent or empty WAL MUST get a definite
immutable main-image inspection when paths, supported read-only access and
complete ownership visibility permit it. Database/sidecar stat signatures,
directory custody and ownership observations MUST agree before and after
the read. Nonempty WAL/journal data, held ownership or changing evidence
MUST leave compatibility unknown. Inaccessible or ambiguous evidence MUST
remain unknown, not imply acceptance. Text is the default and JSON is
explicit (ADR 0021); both MUST include an overall verdict and normal negative
results MUST still print a report with `schema_version: 1`. An inspection
failure MUST have verdict `failed`, distinct from a predicted startup
refusal's `refused`. Exit 28 MUST emit top-level `code: preflight_unavailable`
while preserving the specific unavailable cause in its checks.

Preflight exits are 0 for completed inspected checks with no predicted
refusal, 2 for startup's `invalid_config` refusals, 5 for incompatible stores, 6 for
positively held ownership or changing evidence, 13 for store/unexpected
I/O/internal failure, and 28 (`preflight_unavailable`) when the environment or
unrecovered store prevents a decision here. Stable WAL requiring recovery,
restricted namespaces, unavailable kernel boundaries and ambiguous Btrfs
ownership are unavailable, not retry instructions. Invalid SQLite MUST predict
a store failure rather than unavailability. Unreached phases MAY remain
unknown; independent failures observed together use precedence 13, 5, 2, 6,
28. The result is a snapshot, not a reservation, migration-success promise
or authorization to start models.

`deploy model` without `--wait` returns a deployment ID after durable acceptance. `--wait` waits for the specific accepted target operation, not forever for the deployment to remain ready. Machine-readable JSON and stable error codes are required; exact output layout can be finalized with the CLI tests. Owner decision 2026-09-25: commands that read records (`list`, `status`, `engine list`, `engine detect`) print an aligned, human-readable table by default, terminal or not; `--format json` (or `--json`, or the older `--output json`) prints the JSON result unchanged and reports errors as JSON. List/status commands do not activate models as a side effect.

The management API is the source of semantics for CLI, future UI, and integrations. Required operations cover deployment creation/revision, inspection, lifecycle actions, inventory, invitation/enrollment, events, and effective configuration. Return structured errors such as invalid configuration, unauthorized profile, host unavailable, insufficient resources, queue full, unsupported capability, activation timeout, and unreconciled ownership. Owner decision 2026-09-25: a start that places nothing because no allowed host is eligible for placement (drain-only after version skew, draining, revoked, offline or not reconciled) is refused `host_ineligible` (CLI exit 15), naming each host and why, with the host's and the server's versions for a drain-only host; `capacity_blocked` is reserved for capacity. `start deployment --evict` covers every instance the start activates and plans them together before releasing anyone, never evicting beyond what placement needs; when one instance cannot be placed even with eviction, nothing is released and the refusal (`capacity_blocked`, CLI exit 4) names the instance and each host's need, free and evictable memory. A start refused without eviction for capacity (`capacity_blocked`) names, for each host short of memory, the domain, what the instance needs, what is free and the host's limit there. A start sent while new activations wait for a stop or launch that is not yet confirmed on its host is refused `still_stopping` (HTTP 503, retryable, CLI exit 25), not `reconciliation_required`; nothing is started, and the same start succeeds once it settles. `start deployment --wait` exits 0 only once every instance is ready. Exact HTTP paths and protobuf field numbers are to be frozen in the first implementation plan, not inferred from these command sketches.

> **Amended by [ADR 0018](design/adr/0018-engine-registration.md)** (owner decision 2026-09-25).

`keystone engine detect|add|list|remove` and `keystone list engines` (§4.2) add nine closed codes to the error vocabulary, each with a stable CLI exit: `engine_not_found` (16, the named or picked path has no `vllm-*`/`sglang-*` `dist-info`), `engine_unsupported` (17, its engine family is not one Keystone integrates), `engine_version_failed` (18, the bounded version check failed or timed out), `profile_exists` (19, the name is already registered, declared in the role document, or reserved for a standalone environment profile), `profile_in_use` (20, `engine remove` without `--drain` while a deployment on this machine uses the profile, naming it), `publish_rejected` (21, the running role validated the profile like a startup publication and refused it; the previous approved snapshot is kept), `agent_unreachable` (22, a role is listening on `<state_dir>/control.sock` but did not take or answer the request; with no role listening, `add` and `remove` edit `engines.yaml` under its lock and succeed, and the role publishes the change at its next start, ADR 0018 amendment A3), `not_interactive` (23, `engine add` needs an operator choice — a name or a `detect` pick — and stdin is not a terminal). A deploy naming a `runtime_profile` that no allowed host publishes is refused at once, nothing stored: `profile_not_published` (HTTP 409, CLI exit 24), naming the profile, each allowed host with the profiles it publishes, and the fix (`keystone engine add <path> --name <profile>` on a host, then deploy again). Exit code 9 stays unused.

Engine removal remains direct, without a terminal confirmation, and MUST
accept `--yes` as a no-op. Custom-engine add retains ADR 0031's explicit
default-no confirmation: without a terminal it MUST refuse
`not_interactive` unless `--yes` was passed; declining MUST change nothing.
Ordinary built-in registration needs no custom-program consent.

> **Amended by [ADR 0040](design/adr/0040-web-ui.md)** (owner decisions 2026-10-27).

A web UI built into the server and standalone roles is served under `/ui/` on the management listener and acts only through the management API. Browser sessions, created from one-time sign-in links (`keystone open ui`), are a second management credential with the admin token's authority; the admin bearer token is accepted only from loopback or the connection's own local address. The management API gains sign-in links and sessions, supported-action hints in the snapshot, `POST /management/v1/deployments/check`, host-scoped engine, model-copy and host-configuration routes (capability `host_admin`), custom-engine preview and confirmation, and a playground route (ADR 0040 §2–§12).

> **Amended by [ADR 0044](design/adr/0044-engine-installation.md) §§3–5** (owner decisions 2026-11-30; 0.3.0).

CLI and browser engine installation MUST share read-only preview semantics and domain-separated, operation/host/policy/content-bound plan digests. Execution requires that digest plus terminal confirmation (noninteractive `--yes` still requires the digest), or the installation name typed in the authenticated browser session. Changed inputs or host policy require fresh confirmation. Upload and preview verify data but run no installer, version check or metadata hook. Confirmation starts the retained operation, not a new preview or an automatic retry. A lost reply or reconnect inspects that same operation ID. Installation consent grants neither registration approvals nor deployment authority.
Management and the executing host MUST reject changed description, lock or patch bytes as `confirmation_stale` before checking build capacity or recording a new installation. A memory or disk shortage MUST name the resource and report the requested and available amounts (CLI exit 4), not an internal accounting failure.
A confirmed capacity refusal, including the host's final check before it starts work, leaves the same preview available for explicit confirmation. An uncertain start is not replayed: its reservation remains until the host verifies the outcome.

Authenticated management resources are `POST /management/v1/hosts/{host}/engine-installs/inputs` (bounded digest-verified input chunks), `POST .../engine-installs/preview`, `POST .../engine-installs` (short admission acknowledgement), `GET .../engine-installs` (jobs and receipts), `GET /management/v1/operations/{id}?host=HOST`, and `POST /management/v1/operations/{id}/cancel?host=HOST`. Uninstall uses `POST .../engine-installs/{id}/uninstall/preview` and `POST .../engine-installs/{id}/uninstall`, with its own digest and installation-name confirmation. Long builds run as host-owned durable jobs, not synchronous host-administration replies. The versioned `engine_install_v1` capability is checked before sending any installer control request; a missing capability is named explicitly and ordinary older-host operations remain unchanged.

After success, status prints the exact `keystone engine add PATH --name NAME` handoff and explains the existing deployment approvals; it MUST NOT run the command. Adding a completed managed result attaches receipt provenance alongside, never instead of, its measured fingerprint. Manual registration remains unchanged. Profile removal never deletes installation bytes. Uninstall rechecks registered profiles, active or uncertain processes, and retained deployment bindings from authoritative usage before deleting only receipt-owned files. The build has its own host memory owner and disk charge, never evicts models, and refuses with the accounting reason when current policy, observations or capacity cannot admit it. Uncertainty retains its reservation until verified end evidence.

An uninstall preview reports the entry count, apparent bytes, top-level directories and receipt identity. It gives the digest and host path of the full inventory rather than transferring every path. Confirmation MUST recheck the complete inventory before deleting anything; a changed digest requires fresh consent.
A different filesystem mounted inside the installation MUST NOT be traversed. After interrupted removal, a fresh preview and confirmation can remove what remains of the original directory. The host retains the installation's identity and the role retains its accounting fence until absence is verified.

> **Amended by [ADR 0046](design/adr/0046-desktop-status.md)** (owner decision 2026-12-02; not part of 0.2.0).

`GET /management/v1/desktop/status` and `keystone desktop status` add an
authenticated, versioned, compact, cached-only read for desktop clients (T59).
Text is the default; JSON follows ADR 0021. Schema/API version, controller role,
version and stable installation ID, collection time and event cursor accompany
per-host connectivity and advisory start eligibility, separate unified/GPU/host-RAM
domains (capacity, in use, free, reserved, qualified outside-use bytes, sample
source and age), and deployments/instances with stable identities, placements,
closed engine/API labels, state, accepted operation time, last known
refusal/failure and action hints.
Missing/invalid observations MUST read unavailable, never zero. Unified memory
MUST appear once and MUST NOT be summed with a second representation of RAM.
Reservations are held charges, not observed consumption.
Outside-use attribution MUST be unavailable when missing or incomplete, not zero;
it MUST NOT reveal process identities, counts or paths. The installation ID is the
existing persisted event incarnation, not a host name, and needs no migration.

The read MUST NOT sample hardware, invoke an engine, read `/hosts`, refresh
admission observations or increase sampling cadence. Standalone uses the
controller's last ordinary observations; server uses the latest host reports.
The existing standalone `/hosts` read still samples on request and is not an
alternative polling path. Configuration, paths, environment, keys/credentials,
log tails, outside process identities and request/response content MUST NOT
enter this allowlisted projection. Refusals use closed codes and fixed public
reason/action text; synchronous refusals are bounded process-lifetime records.

Authenticated capabilities advertise projection version, cached-only semantics,
watch support (true with P2) and credential-permitted lifecycle verbs.
Clients MUST fail closed on missing/incompatible required capabilities and
unknown states, and label a parked deployment's Start as Wake. State hints
never replace action-time validation. Memory older than 30 seconds or unavailable
MUST block only Start/Wake, not Park, Stop or Delete; offline or unknown placements
MUST disable every control. The P2 CLI subscription emits a snapshot first,
then full changed status, heartbeat, disconnected and resync records
as NDJSON (`--watch --json`) or simple text lines. It uses one existing
management SSE stream with cursor resume, expiry resnapshot, bounded reconnect
backoff and event-triggered reads coalesced to at most one per second. A fixed
30-second cached read notices observations/freshness without creating samples.
SIGINT, SIGTERM and stdout closure MUST close the upstream stream; slow consumers
MUST NOT create unbounded buffers. The existing stream limit MUST produce a typed
refusal record. T60 covers subscription independently of T59.

P4 implements local desktop grants (T61). Only the local admin bearer may issue,
list or revoke them; browser sessions and grants MUST NOT manage grants.
`desktop authorize --scope read|operate|manage [--name NAME] [--token-file PATH | --print-token]`
returns a 256-bit OS-random `desktop_<64hex>` bearer once; storage retains only
its hash, ULID, metadata and admin fingerprint. Listing exposes id/name/scope,
created_at_ms and nullable last_used_at_ms, never hashes. Last use updates in
memory and writes through at most once/minute. Admin rotation sweeps grants on
role restart; role reinitialization uses a fresh store. No expiration or renewal
is defined: creation and last-use timestamps MUST NOT act as a lease. Migration
68 adds grants after engine installation at 67. A store stamped 67 by the
incompatible desktop preview MUST be refused before migration.

| Desktop endpoint | Credential / allowed operation |
|---|---|
| `GET /management/v1/desktop/grants` | Admin bearer only: list metadata. |
| `POST /management/v1/desktop/grants` | Admin bearer only: issue. |
| `POST /management/v1/desktop/grants/{name-or-id}/revoke` | Admin bearer only: revoke one. |
| `POST /management/v1/desktop/grants/revoke-all` | Admin bearer only: revoke all. |
| `GET /management/v1/desktop/status` | read, operate or manage grant; no query. |
| `GET /management/v1/events?view=desktop[&after=cursor]` | read, operate or manage grant; generic invalidations only. |
| `POST /management/v1/deployments/{id}/actions` | operate or manage: start, park, stop; manage alone also delete; no evict true. |
| `POST /management/v1/deployments/{id}/instances/{index}/actions` | operate or manage: start, stop only; no instance park, delete or evict true. |
| `GET` or `POST /management/v1/inference/keys`; `POST /management/v1/inference/keys/{name-or-id}/revoke` | manage alone: list metadata, create and revoke named keys. Administrator activity records the grant ID and name. |

Grant requests MUST originate from loopback with no forwarding header: any
`x-forwarded-*` or `tailscale-*`, `Forwarded`, `X-Real-IP`, `Via`,
`CF-Connecting-IP`, `True-Client-IP`, `X-Client-IP`, `X-Cluster-Client-IP`,
`Fastly-Client-IP`, `X-Original-Forwarded-For`, `Client-IP` or
`X-Envoy-External-Address`, in one list the admin token's loopback rule shares.
Invalid/unknown tokens and nonlocal or forwarded requests receive
`401 unauthenticated`. All other path/method combinations, including unknown
paths, MUST receive the same typed `403 desktop_scope_refused`, without
exposing route existence. A grant token is looked up first and a match MUST
NOT be charged to any failure budget. Failures take one of four slots and wait
250 ms before 401; slot exhaustion is immediate `429 queue_full` with
`Retry-After: 1`. A token digest with eight failures in 60 seconds MUST be
throttled until its monotonic window ends, with the remaining Retry-After.
The digest map MUST be bounded at 256 entries, reclaim expired entries first,
and use only slots for unseen digests if full. Valid grants and admin
authentication MUST remain unaffected by exhausted failure budgets.
Grant capacity MUST be separate from admin/session capacity: two one-shot status
reads, six event reads, four streams total and at most two per grant. Each grant
may attempt eight stream opens and 64 action requests per rolling minute. Check
the action limit before reading its body or looking up its target; check stream
opens before acquiring shared capacity. Exhaustion returns retryable `429
queue_full` with `Retry-After`. Body reads allow one per grant and four overall;
all grants share one command slot, acquired after body read. Admin/session
capacity remains available. At most 16 grants exist (`409 desktop_grant_limit`).
A refusal is recorded as a deployment's last
problem only for a deployment on record and never for a scope or request-level
refusal. `desktop authorize` prints a token without `--token-file` only to a
terminal, with a one-line warning on stderr, unless `--print-token` is given;
if a token file cannot take the token, the new grant is revoked.
Scopes MUST be immutable and ordered read < operate < manage. Read capabilities
contain no actions; operate contains start/park/stop; manage, admin and sessions
contain start/park/stop/delete, still subject to action-time checks. Manage MUST
be exactly operate plus delete of an existing deployment, never a default.
Issuance MUST warn that manage can delete deployments; changing scope means
revoke and reissue. Any later power requires a separate amendment and review.
Every deployment MUST include the existing snapshot delete hint independently
of credential; instances MUST NOT gain delete. No other route or read exposure
is opened. Every grant action's operation/audit record MUST identify its grant
ID and name in administrator activity. Revocation MUST refuse the next request
without undoing already accepted actions. The desktop SSE selector converts every
durable event to `desktop_changed`, ordinary cursor id, data only
`{"api_version":"1","cursor":"..."}`; revocation MUST cancel grant streams immediately.

Explicit `desktop status` and lifecycle `start|park|stop|delete deployment`
with `--address <loopback-IP:port>` and `--token-file` or inherited `--token-fd`
MUST require no role/admin state or request journal access, including watch.
Lifecycle resolution and cleanup polling MUST read only desktop status, not
snapshot, hosts or configuration. Grant actions MAY omit `deadline_ms`; the
server MUST derive the deployment's normal configured action window. Missing
deadlines under admin/session authentication MUST remain invalid.
Grant-mode `delete --stop` MUST submit Stop, then poll cached status for Stopped
with no open operation for at most a fixed 30 seconds before Delete. Failure to
confirm cleanup, including an offline host or lost connection, MUST report
`cleanup: "pending"` and leave the deployment in place. This client bound MUST
NOT change the server's authoritative cleanup gate or stop window.
Credential storage MUST use an owned 0700 parent and 0600 single-link regular
file, reject symlinks, and create exclusively/no-follow without replacement.
Tokens MUST NOT enter argv or environment. Keep the file across disconnects;
explicitly revoke and remove it when finished. File permissions do not isolate
malicious same-user code or root; header-free loopback tunnels remain an owner
transport risk, not a remote desktop authorization feature.

## 15. Configuration model and generated defaults

### 15.1 Separation of authority

| File/object | Owns | Excludes |
|---|---|---|
| Server YAML | Listeners, authentication, enrollment, state location, scheduler and lifecycle defaults. | Host executable paths, static copies of all enrolled hosts, individual deployment records. |
| Host YAML | Server identity reference, approved inventory, aggregate boundaries, storage pools, ingress, runtime profiles, supervision. | Model-specific allocations, global routing, private independent swap scheduling. |
| Engines file (`engines.yaml`) | Runtime profiles registered with `keystone engine add` or the web UI, in the role's state directory (ADR 0018 amendment A4); written by `keystone engine add`/`remove` and by the role's host administration, merged with the role document at load. | Anything else; a profile name the role document also declares. |
| Deployment YAML | Model identity, runtime profile, placement/topology, per-host budgets, cache choice, route, lifecycle overrides. | Agent secrets, executable installation, controller credentials. |
| Cache-service record | Unique physical allocation, backend identity, client quotas, lifetime and storage policy. | Duplicate per-client charging of the full service. |
| CLI context | Selected management endpoint and credential reference. | A running service role. |
| Engine-install spec (`engine.yaml`) | Closed declarative engine inputs, standard or optional strict mode, patches and requested build limits (ADR 0044). | Commands/hooks, deployment authority, host approvals or raised host ceilings. |
| Installation job and receipt | Host-owned durable operation, input provenance, output manifest, observed hashes/toolchain, effective limits and warnings (ADR 0044). | Runtime-profile registration, qualification, readiness or changes to administrator YAML. |

Operator configuration is not mutable runtime state. Server/agent processes write identities, journals, reservations and operational evidence separately; no continuous rewriting of administrator YAML. Creating a missing configuration during initialization/enrollment is an explicit documented exception.

> **Amended by [ADR 0018](design/adr/0018-engine-registration.md)** (owner decision 2026-09-25).

The engines file is Keystone-owned operational state, not administrator YAML: Keystone writes it only when the operator runs `keystone engine add` or `remove`, under a lock and atomically, with its revision in the first-line comment `# keystone-document-revision: N`. The role's own document is never rewritten.

> **Amended by [ADR 0019](design/adr/0019-discrete-gpu-and-network-endpoint.md)** (owner decision 2026-09-25).

Keystone never rewrites an administrator document. ADR 0019 had sanctioned a one-time migration of the old loopback inference default; it was removed before 0.1.0 (owner decision 2026-09-29), so a stated inference bind, loopback included, is always honoured as written.

> **Amended by [ADR 0028](design/adr/0028-multi-node-engine-groups.md)** (owner decisions 2026-09-25 and 2026-10-05).

A deployment gains `topology` (`tensor_parallel`, `pipeline_parallel`) with exact `placement.hosts`, and `engine_config.env` with `keystone deploy --engine-env`. A host document gains `resource_policy.groups` (`peer_address`, `rendezvous_port_range`, `require_rdma`; flags `--peer-address`, `--rendezvous-ports`, `--require-rdma`; environment `KEYSTONE_PEER_ADDRESS`, `KEYSTONE_RENDEZVOUS_PORTS`, `KEYSTONE_REQUIRE_RDMA`). A profile gains `env` and `security.approved_env` (`keystone engine add --env`, `--approve-env`).

> **Amended by [ADR 0030](design/adr/0030-decision-models.md)** (owner decisions 2026-10-17; vLLM still refused 2026-10-21, §6).

A deployment gains `api`: `chat` (the default) or `decisions`, the API it serves (`POST /v1/chat/completions` or `POST /v1/systemone`). It is part of the frozen revision and of its identity; a revision that omits it serves chat and keeps the fingerprint it had. Resolution refuses `api: decisions` on an installation that cannot serve it (`capability_missing:decisions`: llama.cpp 0.7.0 or newer and SGLang 0.5.22 or newer serve it, read from the installation's registered build; vLLM, whose 0.32.0 reads Clef and Clef-Flash from their text output instead of their decision head, and TensorFold do not yet), with a `topology`, with a declared `deep` or `host_backed` residency (it resolves `restart_only`), and with a stated tool-call or reasoning parser (parsers apply to chat deployments, amending ADR 0024 §1). A host declares the capability `decisions` (ADR 0017); a server never places a decisions deployment on a host without it (`host_capability_missing:decisions`).

> **Amended by [ADR 0031](design/adr/0031-custom-engines.md) amendment A1** (owner decision 2026-10-21).

Custom engine profiles (`engine: custom`) live in a second engines file, `custom-engines.yaml`, beside `engines.yaml`, with the same revision header, lock and atomic write (document kind `custom_engines`). `engines.yaml` keeps its earlier profile shape and refuses `engine: custom`; `custom-engines.yaml` refuses any other engine; a profile name is unique across both files and the role document (`profile_exists`). A custom engine serves the `api` its manifest names, and a deployment's `api` must equal it (`capability_missing:decisions` or `capability_missing:chat`).

> **Amended by [ADR 0033](design/adr/0033-lmcache.md)** (owner decision 2026-10-21) **and [ADR 0034](design/adr/0034-lmcache-by-default.md) §4** (owner decisions 2026-10-27).

A deployment gains `lmcache` (`auto`, the default, `off` or `required`), `lmcache_pool` (`auto`, the default, sized from the model and its context as §7.4 says, or a whole number of GiB, at least 1 GiB, used as given and refused beside `lmcache: off`; anything else is `invalid_config`) and `retention` (`standard`, the default, or `zero`). Each is part of the frozen revision only when stated, so a revision that omits them keeps the fingerprint it had. A host document (standalone: `host`) gains `lmcache` (`auto` or `off`) and `retention` (`standard` or `zero`); `retention: zero` beside a stated `engine_logs: files` refuses the role's start. A profile `engine add` registers carries `lmcache: {version, digest}` when its environment holds LMCache.

> **Amended by [ADR 0042](design/adr/0042-drafter-catalog.md)** (owner decision 2026-11-26).

Alongside `lmcache`, `lmcache_pool` and `retention`, a deployment gains optional
`speculation`, accepting only `off`. It is frozen only when stated; omission
preserves existing behavior and fingerprints. Off refuses declared draft weights
and conflicting host-fixed or deployment speculation rather than overriding them.
It renders llama.cpp `--spec-type none` or TensorFold `--no-drafts`; other
llama.cpp speculation choices remain operator-owned (ADR 0029 §8).
TensorFold `--drafter none` conflicts with off because it does not disable
checkpoint MTP. Omission retains the Python line's conditional `--drafter none`
default (ADR 0023 §5) and the native line's absence of a rendered draft option
(ADR 0039 §§4, 6). Unsupported engine paths refuse the guarantee.

> **Amended by [ADR 0035](design/adr/0035-multi-gpu-one-host.md)** (owner decisions 2026-10-25).

`topology` without two or more `placement.hosts` is one instance on N GPUs of one host (`host`, `placement.selector`, `strategy`, `max_per_host` and `instances` stay allowed, and standalone accepts it); `pipeline_parallel` above 1 there is refused. `topology: auto` lets Keystone choose N, and is refused beside named hosts, `devices`, `resources`, `memory.request` and `memory.startup`. `devices` beside `topology` pins exactly N identical GPUs (`topology_devices_mismatch`, `multi_gpu_mixed_devices`).

> **Amended by [ADR 0036](design/adr/0036-embeddings.md)** (owner decisions 2026-10-27).

`api` gains a third value, `embeddings` (`POST /v1/embeddings`), part of the frozen revision and of its identity as `decisions` is: the same checkpoint served as chat and as embeddings is two revisions. Resolution refuses `api: embeddings` on TensorFold, which has no embeddings route (`capability_missing:embeddings`), with a `topology`, with `host_backed`, with `deep` on llama.cpp or a custom engine (`capability_missing:deep_park`), with a stated tool-call or reasoning parser, and with `lmcache: required` (`lmcache_unavailable:embeddings_unsupported`; LMCache is off for embeddings). vLLM renders `--runner pooling`, SGLang `--is-embedding` and llama.cpp `--embeddings` with `--ubatch-size` and `--batch-size` equal to the per-slot context unless the arguments state them; vLLM's `--runner` and `--convert` and SGLang's `--is-embedding` are reserved on every deployment, and llama.cpp's `--pooling` is ordinary on an embeddings deployment except `none`, which is refused. Owner decision 2026-12-02 (ADR 0036 amendment): embeddings deployments have no certified or uncertified status in text, JSON or the management API. No version is refused or treated differently by version. The guide names the engine versions the embedding live rows run on and names a model and engine pair once its EM1–EM9 rows pass. A custom engine's manifest `api` may be `embeddings`, and a deployment's `api` must equal it (`capability_missing:embeddings`). A host advertises the capability `embeddings`, and an embeddings deployment is never placed on a host without it (`host_capability_missing:embeddings`).
> **Amended by [ADR 0037](design/adr/0037-opentelemetry-trace-context.md) §12** (owner decisions 2026-10-27).

A server document gains `observability.tracing` with `endpoint` (an `http` or `https` URL naming a host, without credentials; absent, tracing is off), `headers_file` (an absolute path; refused without `endpoint`), `sample_ratio` (0.0 to 1.0, default 1.0) and `caller_context` (`parent`, the default, `link` or `ignore`). A host document gains `observability.tracing` with `endpoint`, `headers_file` and `engines` (`off`, the default, or `on`, which needs the endpoint on loopback). In standalone, `server.observability.tracing` covers the whole process and `host.observability.tracing` takes only `engines`, whose engines export to the server block's endpoint. Any other field or value refuses the start. Every field is settable by path (`--set`, `KEYSTONE_SET__`). The settings are role-local, like `engine_logs`: they never reach the document deployments are resolved against, and no deployment or profile field changes them.

> **Amended by [ADR 0041](design/adr/0041-extraction-models.md) §§1–2** (owner decisions 2026-11-04).

`api` gains a fourth value, `extractions`, part of the frozen revision and its identity; revisions without it keep their fingerprints. Currently only a custom engine with a matching manifest is accepted; every built-in native engine path at every currently supported version is refused with `capability_missing:extractions`. The engine-support target includes vLLM, SGLang, llama.cpp and TensorFold, including patched/custom versions serving `/v1/systemone` with `fields`; this does not claim native support. A patched executable can use the existing custom-engine mechanism; enabling its built-in native path requires a qualified implementation. A custom API mismatch is `capability_missing:<requested-api>`. Extractions run on one machine without a `topology`, resolve `restart_only` and refuse `deep` and `host_backed`; tool-call and reasoning parsers are refused (`custom_field_unsupported:<parser>`). LMCache resolves off as for every custom engine. Placement requires both host capabilities `custom_engines` and `extractions`; a host without the latter is refused with `host_capability_missing:extractions`.

An extraction manifest requires `field_types`, a non-empty list of distinct names from `text`, `number`, `date`, `time`, `datetime`, `duration`, `list`, `estimate`, `forecast`; unknown, duplicate or missing types and the field on any other API are `custom_manifest_invalid`. Serialization uses that canonical order, so its digest names the set; changing the set creates a new profile. Other APIs omit the field and retain their manifest digests. `list` covers text, number and date items.

`field_types` does not declare accepted input modalities. A text-only engine must reject unsupported images or PDFs itself; the router cannot reject them before activation from the manifest. The fixed text-only readiness probe proves no media support. No text-only/media capability declaration is included in 0.2.0.

`engine add --custom` shows `field_types` beside `api` for administrator confirmation. Before downgrading to a release without extraction support, remove every extraction engine with `keystone engine remove`: older releases refuse the whole `custom-engines.yaml` file if any manifest carries `field_types`, preventing role startup.
> **Amended by [ADR 0018](design/adr/0018-engine-registration.md) amendment A4** (owner decision 2026-11-13).

The engines files (`engines.yaml`, `custom-engines.yaml`) live in the role's state directory, which the service user writes, and the role itself writes them when engines are added or removed through its management API (ADR 0040 §10–§11), under the same lock and atomic write. A file at the previous location is copied into the state directory once and left unchanged.

> **Amended by [ADR 0044](design/adr/0044-engine-installation.md) §§2–4** (owner decisions 2026-11-30).

Engine specs and optional strict locks are separate from deployment and role YAML. Host policy caps installation limits and owns the user-local destination. Persisted registration/effective-launch build/JIT settings in ADR 0014 amendment A28 are not implemented in S2–S4; reconcile them with A27's reserve-aware startup limits before implementation, and never let installation defaults silently override those limits. Installer settings currently bound only the installer's own commands. Build reservations are separate host owners; cold JIT remains charged to ordinary startup reservations. No deployment or bundle grants executable-installation authority or registration approvals.

### 15.2 No-config behavior

| Situation | Behavior |
|---|---|
| No `--config`; implicit role config exists | Load and validate it. Invalid existing content is an error, not a reset trigger. |
| No `--config`; no implicit server config | Atomically generate safe per-user config/state and protected credentials; start locally authenticated listeners. Print file locations, not secret contents. |
| No implicit standalone config | Generate local server + embedded host defaults; no remote enrollment or engine execution occurs automatically. |
| Host already enrolled | Load its saved configuration and identity. Do not enroll again. |
| Host not enrolled, no config | Generate an offline host template, explain the required join step, and exit without guessing a server. |
| Explicit config path missing or invalid | Fail. Generate only through an explicit `init` or enrollment workflow, never silent startup fallback. |
| Existing identity missing or mismatched | Fail for recovery; do not overwrite trust or silently create a new host identity. |

Creation must be atomic and owner-protected, with no clobber on concurrent starts. Use platform-appropriate per-user config/state paths; system-wide paths require an explicit service installation choice. Run-time role flags can override ordinary settings under documented precedence, not host safety limits or identity checks.

Defaults: local-only listeners with authentication; no public binding, no arbitrary script execution, no automatic engine installation/download, no large host-cache reservation or persistent storage writes until a deployment enables them. Discover inventory but do not execute detected engines merely because they are on PATH. Online enrollment is possible before any profile is eligible.

> **Amended by [ADR 0019](design/adr/0019-discrete-gpu-and-network-endpoint.md)** (owner decision 2026-09-25).

Defaults: the inference listener binds all interfaces (`0.0.0.0:8443`) and requires the API key; `authentication: none` is an explicit opt-out that warns at start when the bind is not loopback. Management listeners stay loopback-only. (Model downloads from Hugging Face and HTTP sources are allowed by default within a bounded store, per the ADR 0008 amendment of 2026-09-25; engines are still never installed automatically.)

`auto` budgets must resolve to finite, versioned, inspectable allocations before launch. Establish a deterministic conservative headroom policy in the implementation ADR; its exact tuned numbers are not inferred from example YAML. Missing recipe estimates require an explicit estimate or controlled verification under a safe reservation, not unbounded startup. If a safe estimate cannot be established, block with a useful diagnostic. This specification does not authorize forced model loading merely to make a generated default appear turnkey.

Material default changes affect new deployments only unless an explicit update is requested. Persist effective values, source/provenance, schema version, and profile revisions with each deployment. Hard constraints compose by intersection; exceeding a host ceiling is an error or queue condition, not silent shrinking.

Explicit engine-install input does not change no-config startup: startup, discovery and preview MUST NOT install, import or execute engines, run version checks or build metadata hooks, or invoke repository scripts. Fetch and preview read and verify data only (ADR 0044 §2).

### 15.3 Validation

Reject unknown Keystone fields, duplicate YAML mapping keys, invalid units, unsatisfied required fields, unsupported role/adapter combinations, conflicting reserved arguments, invalid cache references, and contradictory standalone/remote connections. Secrets use references or protected files. No arbitrary YAML object construction or shell evaluation.

Validate syntax/schema before side effects. Resolve paths and fingerprints locally, then perform distributed preflight. Editing a profile cannot mutate an active process in place; changes require controlled revision/reconciliation. A decrease in host limits below current reservations blocks new admission and reports the condition rather than killing workloads immediately.

Engine-install v1 parsing is closed and bounded: reject mutable source references, inexact declared versions, unknown fields/backends, conflicting source forms, unsafe paths and unsupported patches before effects. Standard mode requires exact declared versions/full source commits and hashed patches, checks supplied index hashes and labels absent hashes as unknown or observed rather than independently pinned. Optional strict mode additionally requires a complete hashed runtime/build lock and, for future execution, offline filesystem/network confinement and enforceable limits; unavailable strict prerequisites refuse strict mode without silently downgrading it. Preview discloses origins, declared downloads, known and unknown sizes/hashes, destination, rendered tool invocations, patches, limits and mode. It discloses standard-mode install-time resolution/network access and, when applicable, bounded parallelism without an enforced memory ceiling; neither a venv nor cgroups imply a filesystem/network sandbox (ADR 0044 §§2–3).

## 16. Illustrative configuration examples

The matching files are included under `examples/`. They are parseable schema sketches, not runnable installations or measured resource recipes. Host names refer to the planned lab; network addresses and all byte/time values are examples. No certificate files, secrets, engine binaries, or checkpoints are included.

A deployment document needs only `name`, `engine` (its runtime profile) and `model`; every other deployment field below is optional and defaulted from the document, the host and the checkpoint when absent (ADR 0014 amendment A4). The examples state every field to show the schema.

The canonical examples use `memory.system` for the host's system physical domain: unified CPU/GPU capacity on a Spark, host RAM only on a discrete-GPU system. A discrete-GPU schema also needs per-device `device_memory` phase budgets; omission must not be interpreted as unlimited VRAM. The first schema ADR should preserve this distinction.

> **Added by [ADR 0041](design/adr/0041-extraction-models.md)** (owner decisions 2026-11-04).

An extraction deployment on a custom profile for a patched vLLM executable whose
manifest declares `api: extractions` and the required `field_types`:

```yaml
name: extractor
engine: vllm-extraction
model: example/extractor
api: extractions
resources: {gpu: 16GiB, ram: 8GiB}
```

These resource figures are illustrative, not measured requirements. The
profile name and checkpoint are examples, not a qualified installation.
It runs restart-only on one machine, without a `topology` or parsers, with
LMCache off, on a host advertising `custom_engines` and `extractions`.
See [Extraction models](guide/deploy.md#extraction-models) for the manifest
and fixed readiness request. The example requires a patched engine that serves
the extraction contract; unpatched native vLLM remains refused. CPU and
fake-engine tests are not live engine qualification.

### 16.1 Server: policy and durable state

```yaml
schema_version: 1
kind: server
name: lab
state_dir: /var/lib/keystone/server
listeners:
  management:
    bind: "10.10.0.10:7443"
    advertise_url: "https://keystone.lab:7443"
    authentication: admin_token
  agents:
    bind: "10.10.0.10:7444"
    advertise_url: "https://keystone.lab:7444"
    authentication: mtls
  inference:
    bind: "10.10.0.10:8443"
    advertise_url: "https://keystone.lab:8443"
    authentication: api_key
tls:
  mode: managed
  identity_dir: /var/lib/keystone/server/identity
enrollment:
  method: invitation
  default_invitation_ttl: "15m"
scheduler:
  residency: exclusive_per_pool
  queue:
    max_requests_per_deployment: 32
    max_buffered_bytes_total: "64MiB"
    wait_timeout: "10m"
lifecycle_defaults:
  activation: on_demand
  parking: auto
  ready_idle_timeout: "5m"
  parked_idle_timeout: "30m"
logging:
  level: info
  log_prompts: false
```

This is an explicitly networked example, not the auto-generated local-only default. Server trust and management authentication must be established before remote use. The bootstrap endpoint uses server TLS plus invitation authorization, distinct from enrolled-agent mutual TLS.

### 16.2 Host: aggregate boundaries and approved runtimes

```yaml
schema_version: 1
kind: host
name: host-a
state_dir: /var/lib/keystone/host
server:
  url: "https://keystone.lab:7444"
  identity_dir: /var/lib/keystone/host/identity
resource_policy:
  allowed_devices: ["gpu:0"]
  memory:
    accounting: auto
    system:
      managed_limit: "96GiB"
      free_reserve: "12GiB"
      host_kv_limit: "16GiB"
      parked_limit: "16GiB"
  max_parked_groups: 3
storage_pools:
  checkpoints:
    path: /srv/models
    access: read_only
  kv-local:
    path: /srv/keystone/kv-cache
    aggregate_limit: "200GiB"
    filesystem_free_reserve: "50GiB"
network:
  ingress:
    mode: when_api_facing
    bind: "10.10.0.21:8444"
    advertise_url: "https://host-a.lab:8444"
    authentication: router_mtls
    tls: managed
  engine_api:
    bind: "127.0.0.1"
    port_range: [8100, 8199]
runtime_profiles:
  vllm-stock:
    adapter: vllm
    launch:
      type: exec
      command: ["/opt/vllm/bin/vllm", "serve"]
      argument_contract: native
  vllm-patched:
    adapter: vllm
    launch:
      type: exec
      command: ["/opt/inference/start-vllm-patched"]
      argument_contract: native
      working_directory: /opt/inference
      environment_file: /etc/keystone/runtime/vllm-patched.env
  sglang-patched:
    adapter: sglang
    launch:
      type: exec
      command: ["/opt/sglang/bin/python", "-m", "sglang.launch_server"]
      argument_contract: native
security:
  allow_development_engine_controls: false
supervision:
  process_mode: foreground
  stop_grace_period: "30s"
logging:
  level: info
  log_prompts: false
```

`free_reserve` and `managed_limit` are simultaneous constraints, not additive allowances. The host-KV and parked limits are sub-limits. Device aliases resolve to stable local identities. A worker host uses its own identity and ingress address; ingress remains inactive while all its assignments are headless. Engine HTTP loopback binding does not restrict the separate engine-peer transport to loopback.

This example opts out of development engine controls explicitly, so a profile needing vLLM development endpoints cannot deep-park under it: a `deep` residency fails resolution and `restart_only` is required. Omitting the setting enables deep parking (ADR 0012).

> **Amended by [ADR 0019](design/adr/0019-discrete-gpu-and-network-endpoint.md)** (owner decision 2026-09-25).

On a discrete-GPU host the resource policy declares host RAM as a `distinct` system domain and each GPU as a `device` domain that names its device (the full document is `examples/host-discrete.yaml`):

```yaml
resource_policy:
  domains:
    system:
      memory: distinct          # host RAM only
      managed_limit: "24GiB"
      free_reserve: "8GiB"
      parked_limit: "12GiB"      # parked residue in host RAM, host_backed copies included
      host_kv_limit: "4GiB"      # host-KV offload budget
    gpu0:
      memory: device
      device: gpu0               # the device whose memory this is
      managed_limit: "14848MiB"
      free_reserve: "1536MiB"
      parked_limit: "2GiB"       # CUDA context left by parked engines
  devices:
    gpu0: {domain: gpu0, sharing: shared}
```

`host_kv_limit` is refused on a device domain, a device domain maps exactly its own device, and a unified domain is never combined with a device domain (`unsupported_gpu_topology`). The agent refuses to start when a device domain does not match the observed GPU (`device_policy_mismatch`).

### 16.3 Single-host deployment: allocations and cache choice

```yaml
schema_version: 1
kind: deployment
name: coding-small
ownership: managed
model:
  path: /srv/models/coding-small-r1
runtime_profile: vllm-patched
placement:
  hosts: ["host-a"]
resources:
  per_host:
    devices: ["gpu:0"]
    memory:
      system:
        activation_peak: "48GiB"
        ready_budget: "40GiB"
        parked_budget: "2GiB"
route:
  model_id: coding-small
lifecycle:
  activation: on_demand
  parking: auto
kv_cache:
  integration: none
engine_config:
  context_length: 65536
  memory:
    kv_cache: "8GiB"
```

`integration: none` disables a Keystone-managed external offload integration; it does not remove the engine's active attention KV or forbid native in-memory prefix caching. All private active allocations must fit the memory contract. These budgets do not assert that an unspecified checkpoint fits; the pinned recipe must be verified. `engine_config` is validated for shape; whether the engine supports the combination on this checkpoint is the user's responsibility (ADR 0011).

> **Amended by [ADR 0030](design/adr/0030-decision-models.md)** (owner decisions 2026-10-17).

A deployment that serves a decision model adds `api: decisions` to this shape, on one machine, without `topology`, with `residency: restart_only` (or none) and no parser setting (§15.1).

### 16.4 Two-host engine group (one TP2 instance) with private host-cache and persistent storage

```yaml
schema_version: 1
kind: deployment
name: coding-large
ownership: managed
model:
  path: /srv/models/coding-large-r1
runtime_profile: sglang-patched
placement:
  hosts: ["host-a", "host-b"]
  # the first host is the head
topology:
  tensor_parallel: 2
  pipeline_parallel: 1
resources:
  per_host:
    devices: ["gpu:0"]
    memory:
      system:
        activation_peak: "80GiB"
        ready_budget: "72GiB"
        parked_budget: "8GiB"
route:
  model_id: coding-large
lifecycle:
  activation: on_demand
  parking: auto
kv_cache:
  integration: hicache
  ownership: private
  availability: required
  per_host:
    host_memory_budget: "6GiB"
    storage:
      pool: kv-local
      max_bytes: "80GiB"
      reclaimable: true
```

The 6 GiB private host cache is included in each applicable phase total, not added again. Its actual retention must fit the parked budget or parking fails/requires reclamation. Disk namespaces survive according to retention policy and remain charged. `required` means an unsupported cache integration blocks this deployment, rather than silently changing semantics. This is a topology/resource example, not proof that any named model supports the chosen combination.

This example is one instance whose engine group spans two hosts. Load-balanced instances are a different shape: `instances: 2` with `placement: {hosts: [host-a, host-b], strategy: spread, max_per_host: 1}` and a single-host topology runs two independent engine groups behind one route (ADR 0013). Group placement: ADR 0028.

A shared-cache variant must reference a registered service identity instead of declaring independent full service allocations per deployment. Until a service/quota schema and backend tests exist, reject that variant clearly; do not implement fake shared quotas with per-client files. The unique-owner accounting contract is required from the foundation milestone even while additional backends are added later.

### 16.5 Generated standalone shape

The generated credentials file still contains the original `api_key` and separate `admin_token`. Revoking or re-creating `default` does not update that file or reimport its old value.

```yaml
schema_version: 1
kind: standalone
server:
  name: local
  state_dir: ./state/server
  listeners:
    management:
      bind: "127.0.0.1:7443"
      authentication: admin_token
    inference:
      bind: "127.0.0.1:8443"
      authentication: api_key
host:
  name: local
  state_dir: ./state/host
  connection: embedded
  resource_policy:
    allowed_devices: auto
    memory:
      accounting: auto
      system:
        managed_limit: auto
        free_reserve: auto
  runtime_profiles: {}
```

Relative paths in this example resolve against the configuration file, not an arbitrary current working directory. An actual auto-generated file uses appropriate per-user absolute paths. No model is started and no inference runtime is executed by this shape. The standalone listeners serve plain HTTP on loopback, so the shape has no `tls` block and a standalone document that states one is refused (§15.3). Older generators wrote `server.tls: {mode: managed, identity_dir: <state root>/identity}`; a block equal to exactly that value is accepted so existing installations keep starting, reported at boot as ignored, and never rewritten (R13). Any other `server.tls` value is refused with its path. An embedded host cannot also specify a remote `server.url`. Numeric `auto` values require resolution before a deployment is admitted.

> **Amended by [ADR 0019](design/adr/0019-discrete-gpu-and-network-endpoint.md)** (owner decision 2026-09-25).

The generated shape states `inference.bind: "0.0.0.0:8443"` (with `authentication: api_key`). The sentence above that standalone listeners "serve plain HTTP on loopback" now reads: standalone listeners serve plain HTTP; use a private network or a TLS reverse proxy. The management listener stays on loopback.

> **Amended by [ADR 0025](design/adr/0025-standalone-memory-limits-and-tensorfold-cap.md)** (owner decision 2026-10-03).

`host.resource_policy.memory.system.managed_limit` and `free_reserve` take `auto` (50 % and 20 % of the observed memory), a size (`90GiB`) or a whole percentage (`75%`), by YAML, `--set` or `KEYSTONE_SET__…`. Together they must fit the observed memory. They apply to the `unified` domain, or to host RAM's `system` domain on a discrete machine, and the stored policy follows them at every start.

> **Amended by [ADR 0040](design/adr/0040-web-ui.md)** (owner decisions 2026-10-27).

The management listener stays on loopback unless the owner sets `server.listeners.management.remote: true` (`--management-remote`, `KEYSTONE_MANAGEMENT_REMOTE`), which allows a non-loopback `bind` over plain HTTP without a warning; optional `public_address` names the origin used in sign-in links (ADR 0040 §1).

## 17. Observability and benchmark evidence

Record operation/generation IDs, state transitions, participant states, reservation decisions, cleanup evidence, queue depth/bytes, activation progress, and failures. Status must distinguish configured capacity, granted reservation, observed use, and unknown observations. Protect high-cardinality metrics from unbounded user input.

Measure queue wait, drain time, park/stop duration, allocation/weight restoration, readiness time, request-to-first-token, total response latency, peak physical memory, retained cache/storage use, failed switches, and cache hit/reload behavior where observable. Report distributions and workload context, not a single best reload RPC.

Compare cold initialization, restart with existing compiler artifacts, immediate park/wake, return after another model creates memory pressure, and persistent-cache hit/miss cases. Record page-cache conditions: a checkpoint reload from an OS cache is not necessarily an NVMe cold read. Include exact engine, hardware, checkpoint, dtype, topology, drafter, storage, and request profile.

No specific Spark wake time, throughput, or percentage speedup is promised. Do not carry earlier conversational benchmark numbers into a product guarantee without independent reproducible evidence.

*Amended by [ADR 0042](design/adr/0042-drafter-catalog.md):* advisory drafter
catalogs live beside recipes and are validated by Keystone. Selection names an
entry and produces an ordinary explicit deployment after host-policy validation;
it never selects automatically, activates a model or downloads a source.
`speculation: off` is durable no-speculation intent and conflicts with enabling
host-fixed or deployment configuration rather than overriding it. Measurements
identify exact pins, engine build, device, context, concurrency, launch settings,
workload, cache conditions, uncertainty and source. `show drafters` and
`compare drafters` must print absent metrics and missing no-drafter baselines as
`unknown`, never zero or omitted. Comparisons never recommend outside measured
scope, and performance never implies quality approval. Existing deployments
without this field are unchanged.

*Amended by [ADR 0037](design/adr/0037-opentelemetry-trace-context.md) §§8, 13, 14:* the measurements above may also be exported as OpenTelemetry traces, opt-in per role. Spans go to a bounded in-memory queue (2048 spans) drained every 5 seconds in batches of at most 512; a full queue drops and counts spans, a failed export is retried a bounded number of times and dropped, and neither delays, fails or changes a request, readiness check or lifecycle step. A role log notice reports drops and export failures at most once a minute; a stopping role flushes for at most 2 seconds. Status shows per role `tracing: off` or `tracing: on → <endpoint>` with spans dropped and the last export error, and per instance `engine tracing: on` or `off (<reason>)`. No tracing cost is promised; it is measured by live row OT8.

## 18. Delivery sequence and module boundaries

These are implementation slices, not dates or time estimates. Each slice must leave a coherent tested product. Preserve the remote-host and resource-owner contracts from the beginning even when first tests use embedded or simulated participants.

| Slice | Deliverable | Exit gate |
|---|---|---|
| F0 — Contracts and foundation | Action-first CLI skeleton; strict config/default behavior; durable objects; resource ledger; abstract host/adapter/launcher contracts; fake engines and transport. | State, allocation, idempotency, and bootstrap/default tests pass without GPUs. |
| F1 — First vLLM path | Standalone/local managed launch and attachment; streaming router; durable deployment submission; restart-only switching; deep parking gated by host policy (default on, host opt-out; ADR 0012). | Two profiles alternate safely; experimental park/reload validated where allowed; failures reconcile. |
| F2 — Shared single-host foundation and SGLang | Close relevant vLLM/shared gaps; add SGLang, declared-tier parking, retained-runtime preinitialization, fit-based coexistence, and API/CLI contracts usable by a future UI. | Concurrent vLLM/SGLang serving and pressure-driven vLLM -> SGLang -> vLLM warm switching pass shared contracts and live verification of the selected recipes on authorized hardware. No parallel controller implementation or silent cold-stop fallback. |
| F3 — Remote host operation | Real invitation enrollment, persisted identity, outbound control stream, private ingress, multi-host ownership and recovery. | CLI-to-server deployment on remote hosts; reconnect, revocation, stale-command and orphan tests. Transport scaffolding may be exercised earlier in F0. |
| F4 — Distributed and cache verification | Named two-Spark group recipes; per-host release evidence; private and shared-cache combinations as supported. | A -> B -> A under worker failure, retained caches, and aggregate pressure; quota and persistence tests. |
| F5 — Broader packaging/backends | Supported service/container launchers, platform packages, compatible restart-only backends, selected API expansion. | Each advertised backend/platform has explicit supported tests and dependency documentation. |

F2 must follow the first working vLLM slice rather than wait behind UI, marketplaces, broad scheduling, or every remote topology. Full remote and multi-node management remain product requirements with named gates, not accidental capabilities of a shell script.

Recommended module boundaries: domain/state, durable store, scheduler/accounting, protocol, controller, router/ingress, host supervision, engine adapters, launchers, CLI/config, and test harness. Exact crate/file layout belongs in the agent's first implementation plan. Prefer small coherent modules, not a monolithic command handler or premature public plugin ABI.

## 19. Decision register and review gates

### Fixed direction

Fresh standalone product; multi-engine with vLLM then SGLang; one CLI for all roles; action-first grammar; external runtimes; explicit placement; durable deployment IDs; distinct attachment/ownership; agent on each directly managed host; ingress on API-facing members; aggregate host boundaries with deployment requests; independent cache ownership; safe generated defaults; declared-tier parking and restart fallback.

### Baseline proposals to record before implementation

| Topic | Proposed baseline | Required action |
|---|---|---|
| Language/package | Rust; one executable per platform. | Record ADR; avoid an unapproved Python/Rust split. |
| Persistence | Embedded transactional server store, local agent journal; SQLite candidate. | Specify atomic acceptance, recovery, migrations, and backups. |
| Remote control | Versioned gRPC + mutual TLS; agent-initiated session. | Freeze schemas, bootstrap authorization, revocation, and reconnection semantics. |
| YAML/API surface | Versioned strict configuration with the boundaries in this spec. | Turn illustrative fields into tested schema and fixtures; document any renaming. |
| Numerical defaults | Conservative, finite, versioned, visible; examples are not calibration. | Select initial policy with tests; do not infer limits from screenshots or marketing capacity. |
| License | Open source; exact license not selected here. | Obtain explicit project-owner selection before publication; do not invent a license grant. |
| Deployment updates | Revision-aware update/restart, no hot mutation. | Specify conflict handling and interruption behavior before adding update commands. |

There are no approved engine-build versions or production-verified Spark recipes in this specification. Live verification on authorized hardware and the development-endpoint security issue are release gates, not missing details an agent can fill with confident assumptions.

## 20. Acceptance test matrix

Every requirement below needs an automated test where feasible; real-engine and hardware gates supplement, not replace, the deterministic suite. Test names are suggested identifiers, not existing tests.

| ID | Scenario | Required evidence |
|---|---|---|
| T01 | Action-first parsing and role startup | Correct role selection; no accidental model start or remote host power-on semantics. |
| T02 | Missing implicit configuration | Safe files/identity created once; local authenticated listeners; no engine execution; a role with no engine profile boots with none and places nothing (§8, M75). |
| T03 | Missing/invalid explicit config or duplicate YAML keys | Clear failure without fallback, file overwrite, or side effects. Host validation and startup refuse invalid identifier characters, fingerprints beyond 256 bytes or with hidden/control characters, and more than 128 profiles or domains, before opening a control session, with the document field and rule. |
| T04 | Concurrent initialization | Atomic creation; one state owner; no credential overwrite. |
| T05 | Invitation enrollment | Server authenticated before secret exchange; one-use/expiry enforced; local key retained. |
| T06 | Reconnect, name collision, revocation, and recovery | Stable identity; no duplicate host; unauthorized replacement/revoked sessions rejected; a revoked host recovers only through an explicit, single-use recovery invitation under its same host id, its old certificate stays refused, and its engines reopen only on fresh proof (ADR 0016). |
| T07 | Online host without prepared runtimes | Inventory visible; deployment preflight fails specifically; no implicit installation. |
| T08 | Non-wait deployment and CLI crash | ID returned after persistence; operation continues; status works from a new client. |
| T09 | Lost response and idempotent retry | One deployment and one launch despite repeated submission. |
| T10 | Administrative stop versus idle stop | Explicit stop immediately sets desired STOPPED and blocks autoactivation; idle eviction remains on-demand eligible. A stop during initialization terminates recorded, live-verified owned processes promptly with the usual grace, without waiting for readiness, and never subsequently admits, becomes READY, or reactivates. Runtime, endpoint, and resource accounting remains until verified exit. Missing or unverifiable process identity retains accounting and a visible deferred stop until ownership can be verified; older peers may defer until initialization settles and explicitly report that limitation. CLI acceptance and status explain `administrative_stop_deferred` without a new refusal. |
| T11 | Attached service | Routing works; no implicit sleep/kill/restart/adoption. |
| T12 | Patched foreground wrapper | Native arguments preserved; signals/exit status and owned descendants handled. |
| T13 | Detached or hidden remote launch | Invalid ownership rejected or managed by an explicit supported launcher. |
| T14 | Reserved flags/profile change; [checkpoint sizing diagnostics](#checkpoint-sizing-diagnostics) | Conflicts fail; effective config shows provenance; a superseded binding identity is not reused. Checkpoint weight counting, draft accounting, identity, layout/table facts and source disk accounting stay unchanged. Non-positive derived KV refusals show request, instance weight, margin and result bytes. Optional root-index diagnostics summarize weight files outside its named shards, list at most three bounded relative paths with sizes, and conditionally explain `model.source.huggingface.files` with a configuration-guide link. No-index, malformed, missing-shard, oversized and traversal cases never change accounting or fail measurement; optional diagnostic evidence and the final refusal text are bounded. The sizing log names the deployment and shows counted bytes and, when present, outside-index count/bytes; launch, wake and park verification do not compute diagnostics. The guide's source-selection and draft examples parse through the deployment parser. |
| T15 | Simultaneous activation requests | Single activation operation and one group; no duplicate processes. |
| T16 | A -> B -> A | Correct generations, model readiness, release evidence, and resource retention. |
| T17 | Active streaming during swap | Drain honors completion/cancellation; a client hang-up closes the engine connection and stays charged until engine quiescence, as does an engine's complete error answer; a client that disconnects from a non-streamed request (a collected chat request or a decision) closes the engine connection too, directly and through a host's ingress, while an answer observed whole before the disconnect still closes the lease completed; a request cancelled before the engine answered it (no output event read, a collected request or decision cut before its answer) stays charged through every idle reading and settles only on the instance's verified stop, and drains do not wait for it; a completed answer may reach the client before its lease close is committed, which still ends the lease completed (a client leaving after its answer does not stop it; a crash before it leaves the lease charged); on an SGLang engine with the capability (ADR 0032) a chat request carries Keystone's request ID as `rid` (never the caller's; directly and through a host's ingress), a cut one is aborted by that ID while the router keeps reading and settles on its own final output read whole within the stream idle bound from the abort, and anything else falls back to the rules above; when requests held until the next stop alone fill a deployment's limit, its instances restart and the verified exit settles them, never with an uncertain request open and never one request below the limit; no premature park or response replay. |
| T18 | Late ingress request | Stale generation/admission token rejected after closure. |
| T19 | Fairness and queue bounds | Busy A cannot reset the window forever; byte/count limits and deadlines enforced. |
| T20 | Park/reload timeout or partial failure | No blind repeated collective; reconcile, quarantine, or verified restart. |
| T21 | vLLM experimental-controls policy | Development controls enabled by default for deep parking and refused when the host opts out (`security.deep_park: disabled`; standalone `KEYSTONE_DEEP_PARK=off`); omitted policy enables; controls reachable only on loopback with the per-launch key; no public admin passthrough; status shows the experimental-controls surface (ADR 0012). |
| T22 | SGLang conformance | Same domain/controller tests pass; no assumption of vLLM sleep semantics. A custom build that keeps the probed shapes launches `restart_only` and `deep`; one missing the saver hooks refuses `deep` and Park with `capability_missing:deep_park` and serves `restart_only`; installation drift is flagged, refused only under `installation_drift: refuse` (§8.1). Kept-deployment launches and adopted restart-parked wakes freeze the current boot publication without reapplying; retained device-domain wakes carry device_total_bytes. With no publication the descriptor has no digest: the entry process starts, imports the engine package and probes its capabilities, then refuses at the argument mapper before the server is launched, with `placement_mismatch` when that import and probe pass. Embedded new-launch spec construction refuses a changed selected physical UUID with placement_inventory_changed; enrolled hosts have no historical UUID comparison; the refusal is terminal for the role's lifetime. Explicit pins remain constraints. Missing mapping, digest mismatch and failed observation have distinct closed codes and actionable hints; an empty boot publication logs one closed-reason warning. |
| T23 | Peak activation versus steady state | Candidate blocked when transient demand exceeds the available budget. |
| T24 | Retained private host caches: 9 + 8 > 16 GiB | Admission blocked until supported reclamation is verified. |
| T25 | Shared cache ownership | Physical service counted once; clients subject to their quotas; one client cannot stop all users. |
| T26 | Unified versus discrete memory | No double-counted unified RAM and no missing per-device VRAM limits, and device-domain observation, derived device and system budgets, and a switch on a small card (ADR 0019). |
| T27 | Overlapping GPU sets / shared host RAM | Exclusive assignment and aggregate limits both enforced without deadlock. |
| T28 | Disk retention and shared filesystem | Stopped engines retain charged cache data; quotas/free reserve cover all writers. |
| T29 | Unknown/external memory pressure | No invented capacity; local agent can reject a stale server plan. |
| T30 | Multi-node start failure | No early route; all partial owners cleaned or quarantined; reservations not prematurely freed. |
| T31 | Head crash with surviving worker | Worker agent supplies ownership evidence and cleanup; no competing activation. |
| T32 | Lost worker connection or expired lease | Reservation remains unavailable until evidence/fencing resolves state. |
| T33 | Controller/agent restart and PID reuse | Reconciliation from durable records; no arbitrary process adoption or killing. |
| T34 | Old command/session replay | Stale generations rejected; ambiguous effects reconciled. A newer host is refused ("upgrade the server first"), an older-than-N-1 or unversioned host is drain-only, and a command needing a capability the host did not declare is refused typed and never sent (ADR 0017). |
| T35 | KV persistence across park and restart | Observed hit/miss behavior correct; incompatible data never reused. |
| T36 | Required versus optional cache outage | Required blocks; optional uses declared fallback, not improvised live reconfiguration. |
| T37 | Security boundaries | Method/path and destination allowlists, credential redaction, no remote shell privilege escalation. Keystone's runtime helpers follow the owner-only rule (group write only through the owner's private group); its private state admits no group write; engine installations get no permission rule (§13.3). A non-loopback inference bind without a key warns; no constant key (ADR 0019). |
| T38 | Server crash with live inference | Honest request failure semantics; no exactly-once/resumable stream claim. |
| T39 | Numerical default change and replay | Existing deployment retains its pinned effective contract until explicit update. |
| T40 | Performance comparison | Reproducible phase/TTFT distributions with cache conditions and pinned profiles; no unsupported speedup claim. |
| T41 | TensorFold conformance | Detection reads metadata only; `engine add` refuses a missing toolchain on the closed PATH; launch arguments and reserved flags; readiness from `/health` and the model list; drain waits for `requests_running: 0` and `busy: false`, signals an exited, not listening or unanswering engine, and leaves one still answering busy unsignalled; `restart_only` park and wake; `deep` refused; a drafter repository id refused; `local_engine.tensorfold` three ways (ADR 0023). The native line: registration from a release directory (version on standard output, `SHA256SUMS`, the capabilities document, the digest over the whole root), 1.0.0 and 1.1.5 certified and other versions uncertified, exact-name reserved options, refusals of `kv_cache_dtype`, drafters and topologies, uncertified checkpoints run with a note, compaction and disk-writing options refused under `retention: zero`, readiness from `/health` `status` and `model_ids` with `max_batch_size` verified, the `/metrics` idle signal, no `/health` fold in load reports, the loopback check (ADR 0039). |
| T42 | llama.cpp conformance | Detection executes nothing; `engine add` reads the version from standard error and refuses a machine with `/etc/llama.cpp/config.ini`; launch arguments and reserved options in every alias, negative form and `_` spelling; the KV layout; readiness and the check of the rendered values; the `/metrics` idle gate; `restart_only` park and wake; `deep` refused; `cache_salt` refused; a draft model outside the approved paths refused; `local_engine.llamacpp` three ways (ADR 0029). |
| T43 | Decision models | `api` resolves and round-trips through the frozen revision, and a revision without it keeps its fingerprint; it is refused on an engine without the capability (`capability_missing:decisions`), with a `topology`, a parking residency or a stated parser; `POST /v1/systemone` is validated, routed, admitted, leased and settled like chat; the mismatched endpoint is refused before activation; a decisions deployment becomes ready only on a well-formed fixed decision; the canary passes within tolerance and fails on a changed pick; an old host never receives a decisions deployment (`host_capability_missing:decisions`) (ADR 0030). |
| T44 | Custom engines | `engine add --custom` executes nothing, requires `--name`, refuses an unknown or missing required placeholder, a reserved environment name and `--deep-park enabled`, asks for confirmation (or `--yes`, else `not_interactive`) and writes the manifest into `custom-engines.yaml` with its digest; `engines.yaml` refuses `engine: custom`, `custom-engines.yaml` refuses any other engine, and a profile name is unique across both files and the role document; the digest covers the executable, the whole environment with its interpreter, or the manifest's `environment` root, and drift is flagged and refused only under `installation_drift: refuse`; rendering substitutes each placeholder into one argument, never through a shell, with `{host}` 127.0.0.1 and the leased port; a deployment is refused with a parking residency, a `topology`, no `resources`, `extra_args`, a parser, a typed engine field, a mismatched `api`, or an unset `{context_length}`; placement refuses a host without `custom_engines`; readiness passes only on the API's probe (chat and decisions); an owned listener off loopback stops the launch with `custom_listener_exposed`; with an idle signal a cancelling request settles on idle readings after the hang-up and never on missing or malformed ones; without one, a request cancelled by a hang-up, a deadline cut or an engine error stays charged while the engine runs, drains do not wait for it, and it settles on the stop's verified exit and not before, with the reservation held until then; status shows the cancelling count and how it settles; `cache_salt` is refused; a release before 0.1.6 ignores `custom-engines.yaml` (ADR 0031, amendment A1). Tests also tag T13, T14, T17, T37 and T43 where they apply. |
| T45 | LMCache | The supported-engine table resolves on, and off with each reason, for every engine and version, decision deployments included; the launch-time check by shape (salt threading on SGLang's unified path included) passes on supported shapes and fails `check_failed` naming what is missing, executing nothing; `lmcache: off` renders no server and no connector; a host's `lmcache: off` and `retention: zero` turn every deployment off and refuse `required` at placement; the server's argument vector, closed environment, loopback listener check and start bound; an engine that fails with the connector is relaunched once without it and later launches of that revision on that profile skip it, `required` failing instead; a server exit while serving fails the instance; the connector rendering; LMCache options and `LMCACHE_*` refused; the effective salt digest; the charge (pool plus allowance, then measured) in the system domain, against `host_kv_limit`, kept while parked; after a restart-park the stopped engine's KV stays charged through the wake and the Ready instance until a GPU reading of the server shows it released, and no reading from the park's arm until then is recorded as the measurement (ADR 0033 A13); `restart_only` keeps the server across the restart; parking wins outside the qualified table; zero retention; status, JSON, `engine list` and the `lmcache_off` event (ADR 0033). ADR 0034: a parking residency renders engine-driven transfer (`--supported-transfer-mode engine_driven` and the connectors' `lmcache.mp.mp_transfer_mode`) and `restart_only` keeps LMCache-driven transfer until LC16 and LC18 pass; every server renders `--eviction-trigger-watermark 0.8 --eviction-ratio 0.2`; the launch-time check fails each missing piece; `lmcache: required` outside the qualified table, or on several GPUs, runs uncertified (status, JSON `certified: false`, `lmcache_uncertified`) while `auto` stays off with `park_unqualified` or `multi_gpu_unqualified`; `lmcache_pool: auto` follows the table of examples, its cap and its warning (`lmcache_pool_short`), shrinks to the room left or runs without LMCache (`host_kv_room`), and an enrolled host's pool uses the basis that host reported. |
| T46 | One model across several GPUs of one host | `topology.tensor_parallel: N` without hosts resolves to one instance on N GPUs, on an enrolled host and on standalone; a world size of 1 keeps every revision byte-identical; `devices` with a count other than N, pinned GPUs of different products, `pipeline_parallel` > 1, a unified host, TensorFold, a custom engine, `api: decisions` and an N that does not divide the attention heads (vLLM, SGLang) are refused with their codes; a host with fewer GPUs is `insufficient_gpus`. `topology: auto` records the candidate table, chooses the smallest N whose per-GPU charge fits the cards' managed limits, keeps it for the launch's life, renders the explicit N's command, narrows to N = 1 under a requirement only one GPU meets, is refused beside `devices`, named hosts or a declared per-GPU charge, and journals `topology_auto_changed`; every refusal for memory or GPU count names what would fit. Placement picks the set with the largest smallest headroom and evicts by the smallest union of victims; admission charges each GPU its rank and the system domain the per-rank overhead, all or nothing. The collector's per-GPU rows credit each GPU's domain separately; an unknown UUID refuses the sample. vLLM, SGLang and llama.cpp render the device list and N, and a drift is refused; the loopback pin holds. A launch whose owned process listens off loopback fails `engine_listener_exposed`. Ranks are named from per-GPU readings; a rank's exit fails the instance and nothing is released until every process is gone; a stalled request with a failing probe fails `tp_stalled`. Deep parking at N > 1 is refused while the support data says false, and with it true the park settles only on every GPU's evidence. An older host is refused `host_capability_missing:local_tensor_parallel`. |
| T47 | Embedding models | `api: embeddings` resolves and round-trips through the frozen revision; it resolves on vLLM, SGLang and llama.cpp at every version, without a certified or uncertified status in text, JSON or the management API, and is refused on TensorFold (`capability_missing:embeddings`), with a `topology`, with `host_backed`, with `deep` on llama.cpp and custom engines, with a stated parser and with `lmcache: required`; a vLLM or SGLang deployment that states no residency resolves `deep`, and `restart_only` with a stated `deep` refused while that engine's support data has embeddings parking off; the reserved vLLM and SGLang options are refused on every deployment and `--pooling none` on llama.cpp; each engine renders its option and llama.cpp its batch sizes; `POST /v1/embeddings` accepts each input shape and refuses every other field, empty inputs, mixed arrays, more than 2048 inputs, negative or oversized token IDs, `bytes` and `stream`; it is routed, admitted and leased like decisions; the mismatched endpoints are refused before activation; the answer reaches the client before the engine has finished it; `model` is rewritten before `data`, after it and split across chunks, and nothing else is; a 2048-input `float` answer of 4096-dimension vectors streams through without the router's memory growing with it; an answer with the wrong count, a repeated index, ragged vectors, a non-finite value, the wrong `dimensions`, an oversized token, invalid JSON or a closed connection is uncertain and reaches the client without its closing brace; an engine 400 is `engine_rejected`; llama.cpp refuses a non-native `dimensions`; a cut request keeps its engine connection open, is read to its end and settles on a complete answer and not before; a cut request whose answer breaks settles at the verified stop, and a full deployment of them restarts; the deployment is ready only on a well-formed fixed embedding and never on a chat probe; a vLLM or SGLang deployment parks and wakes, and the canary runs after every wake and every restart, passes within the tolerance and fails on a changed dimension or a vector beyond it; a reference from another kind or version is not compared; an old host never receives an embeddings deployment (`host_capability_missing:embeddings`); `keystone.metrics` holds only measured figures and comes before the closing brace (ADR 0036). |
| T48 | Trace context | With no endpoint, no trace header is parsed, no exporter or task exists, no connection is opened and nothing is sent to an ingress or engine (requests with and without `traceparent` produce identical outbound requests); the parser accepts and rejects the W3C vectors (valid `00`; uppercase hex, all-zero trace or parent ID, version `ff`, short higher version, two `traceparent` headers: ignored, a new trace, `tracestate` dropped; a higher version with extra fields accepted; `tracestate` joined across headers, dropped over 512 bytes or 32 members or without a valid `traceparent`) and never refuses a request for them; a request failing authentication creates no span; spans, names, kinds and parentage match ADR 0037 §3 for a streamed and a collected chat request, a decision, a queue wait, a failover, a refusal at each stage, a cut (hang-up, deadline, idle) with its later `keystone.settle`, and an activation (own trace, linked from each joined request's `activation_wait`, recorded at ratio 0); every exported attribute key is in ADR 0037 §5's allow-list; requests whose prompt, messages, tool arguments, `cache_salt`, `model` string, `X-Request-Id`, API key and engine error body each carry a sentinel export no byte of any sentinel; `caller_context` `parent`, `link`, `ignore`; sampling by ratio and by the caller's flag, with unsampled context still propagated with the flag clear; the `traceparent` sent to the ingress has the forward span as parent and reaches only a host declaring `trace_context`; the ingress ignores the headers on an unauthenticated request, rebuilds them for the engine only on a launch with engine tracing, and passes the context on when the host has no endpoint; the command envelope carries the context and the journaled payload and digest are unchanged; engine rendering is exactly ADR 0037 §7's for vLLM and SGLang and absent for every other engine, a group, `engines: off`, `retention: zero` and a missing package (with each reason); the owned options are refused in every spelling and the reserved names with `engine_env_reserved:<name>`; a non-loopback endpoint with `engines: on`, a bad ratio and the other invalid settings refuse the start; `OTEL_*` in the role's environment changes nothing; a full queue drops and counts spans, and an unreachable collector delays no request; `headers_file` values never appear in logs, `config show` or status (ADR 0037). |
| T49 | Retired in 0.3.0 | Historical release holdout; T68 covers saved state. |
| T50 | Extraction models | `api: extractions` resolves only on a custom engine with a matching manifest and round-trips through the frozen revision; a revision without it keeps its fingerprint; `field_types` is validated, normalized and digested; native engines, a `topology`, a parking residency and a parser are refused; an old host never receives an extractions deployment; `POST /v1/systemone` validates the `fields` contract, refuses an undeclared type and the other API's shape before activation, and is routed, admitted, leased and settled like a decision; readiness passes only on a well-formed fixed extraction of the declared types; the canary passes within tolerance and fails on a changed value, a move of more than one step or a probability moved by more than 0.05 (ADR 0041). |
| T51 | Advisory drafter catalogs | Immutable pin and evidenced lineage validation; unsupported methods refused for deployment generation while measured-only evidence remains readable; explicit off renders llama.cpp `--spec-type none` and TensorFold `--no-drafts`, and conflicts with built-in or host-fixed speculation, including TensorFold `--drafter none` because it does not disable checkpoint MTP; generated deployments use ordinary memory and security validation; existing deployments and fingerprints unchanged; comparisons match exact target, drafter, engine build, device, context, concurrency and launch settings; show and compare print absent metrics and missing baselines as unknown, never zero or omitted; a slower drafter remains slower, and output never implies quality approval or recommends outside measured scope (ADR 0042). |
| T52 | Fixed engine memory share | vLLM and SGLang render the declared share exactly, with no explicit KV byte grant or derived KV/state cap; raw share flags remain refused with a pointer to the typed field; a declared startup peak is the cold and Ready charge plus device/communication allowances, never replaced by stored measurements, with separate host RAM on discrete cards; both published unified fixtures fit or refuse their managed limits; below-weights and above-capacity declarations have named refusals; absent startup preserves conservative charges; discrete and unified fixtures refuse an excessive managed charge and insufficient current availability; byte grants and explicit resources conflict; unsupported engines and an omitted context are refused clearly; absent fields preserve pre-field fingerprints and encoding, and changing a share or declared peak changes declared and effective fingerprints; snapshots round-trip; runtime refuses missing or changed unified totals; both reboot-total directions and startup shapes rematerialize standalone as a new revision only when the total changed, recording both totals, while accepted server-and-host starts, role restarts and reboot reconnects refuse truthfully before admission without altering identity; discrete cards retain a policy ceiling and use a fresh observed card total at each launch; tighter cgroups remain distinct from changed totals; native capacity is reported unknown until startup while the explicit context is retained; a Fake engine's observed peak above a declared charge fails before Ready, stops through owned settlement and records no enlarged measurement. CPU and Fake-engine tests are not qualification. |
| T53 | Inkling2 loop models | Real pinned config distinguishes 24 physical layers from 48 visits, eight global and forty local caches, a 1024-token window, BF16 convolution state and a bundled three-layer draft; retained allocation-log values agree with the formulas; SGLang fitting/rendering share the looped assessment, unknown shapes/precision refuse and fixed-share pools stay visibly engine-sized; explicit `inkling` reasoning and `inkling2` tools need no template detection; readiness/wake use checkpoint identity and `reasoning_effort: "none"`; parking defaults to `restart_only` or refuses, including deferred inspection; noneditable PR metadata registers uncertified and editable installs remain refused. Managed protected startup, actual pool/context admission, exact-OK readiness and repeated restart-only lifecycle on GB10 remain live gates. CPU and Fake-engine tests are not qualification (ADR 0014 A26). |
| T54 | Discrete first-start host RAM | The 18.8 GB eager-loading checkpoint is not charged only 4 GiB against a 16 GiB system limit; loader-specific streaming and conservative rules, declared/measured precedence, solo first start and later 28,262,187,008-byte refusal, independent card limits, every TP worker, no duplicated CPU backup, fixed-share host accounting, exact legacy snapshots and unchanged fingerprints for unchanged charges; validation exposes the estimate. |
| T55 | Kernel-build timeout diagnostic | Watched vLLM/SGLang/Python TensorFold startup expiry with an owned compiler reports `kernel_build_timeout` through known start/wake wrappers: Initialize records the operation code, wake preserves its existing uncertainty state and exposes the build hint; arbitrary engine/log/argument substrings do not classify; no-compiler expiry remains generic; LMCache `auto` suppresses only observed-build fallback and ordinary failure retains its once-only fallback; a failed Initialize remains terminal, cleanup stays charged until proven, and a fresh Start or policy-eligible inference activation can retry after cleanup; default windows, explicit controls and stored snapshots are unchanged (ADR 0014 A27). |
| T56 | Declarative engine installation and read-only preview (S2; ADR 0044) | Closed v1 parsing rejects mutable refs, inexact versions, unknown fields, conflicting source forms, unsupported backends and unsafe patches/paths; standard mode permits missing index hashes but detects supplied-hash mismatches and labels hash coverage honestly; strict locks require complete artifact/tool/runtime/build hashes and reject incomplete or mismatched locks; preview identifies mode, origins, destination, patches, limits, known/unknown downloads and standard-mode resolution/network and unenforced-memory warnings. Parsing/preview execute no subprocess, package import, version check, metadata hook, installer or network fetch and leave input files unchanged. CPU evidence is not recipe qualification; S2 implements no installation, registration or deployment execution. |
| T57 | Owner-confirmed user-local engine installer (S3; ADR 0044) | CPU-only temporary fixtures cover digest-bound execution, private destinations, immutable receipts with observed versions/origins/hash coverage and complete output manifests, bounded resource accounting or explicit unenforced-memory warnings, cancellation/restart reconciliation, and receipt-owned removal refusing registered or active/uncertain use. Closed explicit submodules require full commits and unique safe paths, including explicitly declared nested paths without repository-driven recursion; strict locks match those pins. Binary-only package policy, selected-index isolation, per-install pip reports, isolated Git and local-only source-wheel installation bind the plan digest. Installation does not register, approve, qualify or deploy an engine; CPU fixtures do not establish real-engine or cold-JIT qualification. |
| T58 | Engine installation CLI, management and registration handoff (S4; ADR 0044) | Text-default and JSON commands expose preview, digest-confirmed durable start, inspection, cancellation, receipt listing and separately confirmed uninstall. Stale consent and missing `engine_install_v1` are refused by name; disconnect/reconnect inspects the same operation without rebuilding. Success prints but does not execute registration. Managed add retains receipt provenance and measured fingerprint; manual add has no receipt provenance. Real profile/process/retained-binding usage refuses uninstall. The build's separate real-ledger memory/disk owner appears, never evicts deployments, and releases only after verified end evidence. CPU fixtures are offline and do not qualify an engine recipe. |
| T59 | Cached desktop status (ADR 0046 P1/P3/P5) | Authenticated endpoint and one-read CLI text/JSON; schema/API/capability versions; equivalent-state fixtures and recursive forbidden-key/path/key checks; repeated composed-route reads call neither counting sampler nor Fake engine; unified memory once, missing/invalid observations unavailable, independent healthy/offline hosts, unknown states fail closed, refusal preserves actual state and fixed reason/action. Safe summaries: qualified zero/nonzero/unavailable outside attribution and bounded remainders, never identities/counts or overlapping unified bytes; closed engine/API labels and undecodable revisions; exact durable accepted operation timestamp or null, never guessed; healthy/offline/revoked/draining/unreconciled/version host eligibility and precedence; installation identity stable across restart/admin rotation/retention, distinct for independent or reinitialized roles. All summaries retain unchanged forbidden-content and zero-probe checks, CLI text and fixture equivalence. Tests tagged T59 in management desktop tests, CLI desktop status, controller observation cache and web vocabulary. |
| T60 | Desktop status subscription (ADR 0046 P2) | Watch fixture envelopes match serialization; initial authoritative snapshot even with --after; full changed status, 15-second heartbeat, one upstream stream and cursor resume across disconnect/300-second lifetime; expiry, invalid cursors and terminal resnapshot errors resync then snapshot; coalesced reads at most once/second and 30-second idle cached reads; bounded backoff/Retry-After; auth/version refusals stop; SIGINT/SIGTERM/stdout closure cancel upstream; bounded slow-consumer state and complete pending-line handling; stream-limit queue_full yields a typed disconnected record; zero sampler/engine calls. Tests tagged T60 in CLI desktop_watch and management desktop status. |
| T61 | Local desktop grants and lifecycle (ADR 0046 P4 and 2026-12-02 amendment) | OS-random 256-bit hash-only named grants, metadata without hashes, 16-grant limit; admin-only issue/list/revoke, no session/grant escalation; immutable read/operate/manage scope and explicit manage warning; private single-link file/inherited-FD sources with explicit loopback address, exclusive/no-follow creation and unsafe/existing-target refusal; exact route/method/verb allowlists and generated-router default-deny walk for every scope, including unknown routes; no eviction or instance park/delete; all forwarding families and nonloopback peers refused; filtered payload-free SSE, immediate revoke/revoke-all stream cancellation and next-request refusal; restart fingerprint sweep, fresh reinitialized store, nullable first use and at-most-minute persistence. Hardened authentication: valid-first lookup never charged or locked out, four 250-ms failure slots, 8/60-second per-token throttle, bounded 256-digest map with expired reclamation, monotonic windows and Retry-After. Separate six-read/four-stream/two-per-grant/one-command budgets leave admin/session reads, streams and commands unaffected, including slow grant bodies. Only existing-deployment action refusals retained; delivery failure revokes, stdout warning/terminal rule; fixed public vocabulary. Delete allowed only manage/admin/session, correct capabilities for every credential, snapshot-equivalent deployment delete hints and manage fixtures. Lifecycle CLI uses only status for ID/revision and cleanup, no role/admin state/journal or snapshot/hosts/configuration; omitted grant deadline derives configured window, admin omission remains invalid; existing action receipts/revisions/idempotency, 30-second cached stop/delete wait and pending/offline result preserve server cleanup gate. Every action audit record identifies grant ID/name in admin activity. CPU and Fake-engine tests are not qualification; fresh amendment security review, deep suite and real desktop-VM issuance/actions/revocation remain owed. |
| T62 | Default inference key (T02; ADR 0050 §§1, 4) | Fresh credentials work. Upgrading the released store imports its key atomically without changing the file; restart never resurrects a revoked key. |
| T63 | Named keys and management authority (T03, T37; ADR 0050 §§2–5) | Stable IDs, reusable names, 1–16 active keys, hash-only storage, bounded audit and private one-time delivery. Only administrator, signed-in browser and desktop `manage` may manage keys. |
| T64 | Per-request revocation (T17, T19; ADR 0050 §4) | A new request using a revoked key is refused while an accepted stream finishes. No-auth mode remains keyless. |
| T67 | Offline model loading (§13.3) | vLLM, SGLang, custom engines and Python TensorFold always pin `HF_HUB_OFFLINE=1` and `TRANSFORMERS_OFFLINE=1`; native TensorFold keeps the Hub pin only; llama.cpp passes `--offline`. A vLLM or SGLang launch from a local directory without a config or tokenizer file (a draft model: without a config file) is refused `source_incomplete:config`, `source_incomplete:tokenizer` or `source_incomplete:draft_config` before it is accepted or journaled, by a host agent (single launch and group member) and by the embedded host; the agent stores no key and registers no ingress entry, a group launch is answered at once, and status shows the code with its hint. A server without the `source_incomplete` capability is sent the baseline refusal. |
| T68 | Removed engine | Open and list a store containing a saved TensorRT-LLM deployment. Refuse its start before reservation or launch, keep other deployments runnable, and list and remove its saved profile without inspecting its executable. |
| T73 | Harness set-up and inverse (ADR 0052 §§1–4) | In a temporary home, configure each adapter for chat without the stored-completions parameter, filter routes including parked routes, deliver a distinct private key, inspect status offline, refresh with consent, and undo configuration. A fixture is not a real-engine qualification. |
| T74 | Preserve harness configuration (ADR 0052 §5) | Refuse foreign and edited entries by default. Forced replacement saves exclusive private backups and leaves other providers and defaults alone. |
| T75 | Key and file failure (ADR 0052 §§4–6) | Refuse unsafe files. A write or discovery failure after creation revokes that ID or records pending revocation. A role without named keys returns `unsupported` (exit 5). |

T44 also pins custom-manifest versions as printable ASCII, including `+` and
spaces, within 128 bytes, refused locally with the offending character and rule.
T03/T34 pin the host-document and server publication validators to one shared
definition. Already-registered manifests keep their previous non-blank, bounded,
controls-free version reader: standalone upgrades retain them; hosts skip
unpublishable registrations with a warning naming the profile, engines file and
ASCII re-registration remedy. The server reads visible Unicode fingerprints and
installation versions, refusing format, invisible, control, private-use,
unassigned and non-ASCII separator characters. Three-profile session tests retain
all profiles for the reported `1.1.0-dev+0f72a8695+loopfix` version.
Older servers may still deny Unicode registrations; 0.2.0-rc servers also refuse
installation versions containing spaces. The same-minor version gate does not
prevent a newer host from connecting to those servers: upgrade the server first,
or re-register with a space-free ASCII version. Per-profile rejection is not
implemented: a peer bypassing local validation can still lose its session.
T26/T29 additionally require environment-derived diagnostic labels to be
display-safe before publication: unsafe process names become fixed placeholders,
unsafe other-role state paths are omitted, and unsafe cgroup paths use a fixed
bounded token. Producers retain PIDs, memory evidence and totals. At attach,
republish and refresh the server drops invalid optional outside-process evidence
and blanks invalid memory-source text, accepting the remaining inventory even
from older hosts. Optional diagnostic text cannot deny a control session.

Multi-node live rows MN1–MN9 (ADR 0028) supplement T16, T20, T22, T30–T32 on two hosts.

Live rows CE1–CE4 (ADR 0031) supplement T44 on one host with a decisions custom engine.

Live rows LC1–LC11 (ADR 0033) supplement T45 on host A with vLLM 0.32.0 and SGLang 0.5.22 environments holding LMCache 0.5.6. Live rows LC12–LC18 (ADR 0034) add deep parking with engine-driven transfer on host A, and LC13–LC16 `host_backed` on one discrete-GPU machine; only rows they pass enter the qualified table.

Live rows MG1–MG14 (ADR 0035) supplement T46 on one rented machine with two identical discrete GPUs (`scripts/live/multi-gpu/`).

Live rows EM1–EM9 (ADR 0036) supplement T47 on host A with vLLM 0.34.0, SGLang 0.5.23 and llama.cpp 1.1.0. The guide names a model and engine pair once its applicable rows pass; rows have begun, and no pair has passed all its rows yet. The guide table records source audited at vLLM 0.32.0, SGLang 0.5.22 and llama.cpp 0.7.0, not the live-row versions. EM6 is vLLM-only (accepted ADR 0036 amendment, owner decision 2026-11-11): SGLang's protected entry skips the approved observational hook, and llama.cpp is not an ASGI server. vLLM EM6 evidence does not qualify either other engine.
Live rows OT1–OT11 (ADR 0037) supplement T48 on host A (and host B for the remote rows) with an OpenTelemetry Collector on loopback.

The first real-hardware proof is two managed deployments sharing one exclusive pool with correct restart-only service, a live-verified deep-park path where permitted, and repeated recovery tests. The second proof adds mixed-engine concurrent serving when capacity permits, sequential preinitialization, and pressure-driven warm switching without changing the controller model. Remote and two-Spark certification follow their explicit gates.

## 21. Revision history and source boundary

### Changes from revision 0.1

Added standalone/remote role boundaries, per-host agents and head-only ingress, explicit deployment/attachment ownership, action-first CLI, control-plane deployment with durable IDs, host invitation enrollment, native/custom runtime contracts, aggregate resource-owner accounting, shared-cache capacity, default generation, and a traceable acceptance matrix. Replaced the previous combined host/deployment resource configuration. Remote control is now a first-class designed interface, with live verification staged in delivery.

### Later amendments

- 2026-12-03, [ADR 0038 removal amendment](design/adr/0038-tensorrt-llm-engine.md#amendment-removal-in-030-owner-decision-2026-12-03) (0.3.0): remove the built-in TensorRT-LLM implementation and its live qualification rows. Saved profiles remain readable and removable. Saved deployments still list, but cannot start or reserve resources (§1.1 R01, §9.4, §20 T68).

- 2026-12-03, [ADR 0038 amendment](design/adr/0038-tensorrt-llm-engine.md) (0.2.x): keep TensorRT-LLM out of the release, with the named refusal, exit 5 and saved-profile removal command (§1.1 R01, §9.4, historical T49).

- 2026-12-02, [ADR 0036 amendment](design/adr/0036-embeddings.md#amendment--2026-12-02-no-deployment-certification-status) (owner decision): embeddings deployments have no certified or uncertified status in text, JSON or the management API (§15.1, T47). The guide names live-row engine versions and names a model and engine pair once its rows pass; rows have begun, and none has passed all its rows yet (§20).

- 2026-11-26, [ADR 0042](design/adr/0042-drafter-catalog.md) (owner decision, issue #273 A and B): recipe-local advisory drafter catalogs with immutable pins, evidenced lineage and explicit no-speculation alternatives; local read-only display, validation, comparisons and ordinary deployment generation; measured scopes and explicit no-drafter baselines, unknown observations and separate quality evidence (§§14, 15.1, 17, 20, T51).

- 2026-11-04, [ADR 0041](design/adr/0041-extraction-models.md) (implementation landing; generic API decisions of 2026-11-04 and combined release-scope decision of 2026-11-23): extraction support ships in the combined 0.2.0 integration release-candidate pull request, preserving main's browser-auth schema v59 and adding embeddings, LMCache defaults, tracing and extraction at v60–63; a fourth `api` value `extractions`, currently custom engines only with manifest `field_types` and the host capability `extractions` (§15.1, §16); a second closed `POST /v1/systemone` shape selected by deployment API, pre-activation shape and type refusals, discovery and decision-equivalent routing, leases, settlement and metrics (§10); fixed extraction readiness of declared types and its typed wake check (§6.1); conformance row T50 (§20).

- 2026-10-28, [ADR 0034](design/adr/0034-lmcache-by-default.md) (implementation landing; owner decisions and rule of 2026-10-27): parking residencies use LMCache with engine-driven transfer, on certified combinations by default and as an uncertified setup under `lmcache: required` (no longer refused, also on several GPUs of one host); `lmcache_pool: auto`, the default, sizes the pool to one full context of the model after eviction, capped at `host_kv_limit`, shrunk to the room left or off (`host_kv_room`) instead of refused (§7.4, §9.1, §9.2, §15.1, §20, T45, LC12–LC18).
- 2026-10-27, [ADR 0036](design/adr/0036-embeddings.md) (implementation landing; owner decisions of 2026-10-27): embedding models, a third `api` value `embeddings`, refused on TensorFold, with a `topology`, `host_backed`, a parser or `lmcache: required`, `certified` or `uncertified` by engine version and never refused for it, and the host capability `embeddings` (§15.1, T47); readiness on a fixed embedding and a canary comparing vectors by relative distance after every wake and restart (§6.1); `deep` parking on vLLM and SGLang, `restart_only` on llama.cpp and custom engines (§6.2, §9.1, §9.2); non-streaming `POST /v1/embeddings` with OpenAI's closed contract, the answer streamed through with incremental checks and `model` rewritten and no size limit, and a cut request read to its end and settled on its answer (§10, T47).
- 2026-10-28, [ADR 0037](design/adr/0037-opentelemetry-trace-context.md) (implementation landing; owner decisions of 2026-10-27): W3C trace context and Keystone's own spans exported over OTLP/HTTP, off until a role names `observability.tracing.endpoint`; caller headers read after authentication, never refused, replaced rather than relayed; activations as their own traces; the host capability `trace_context` and the command envelope's `trace_parent` outside the journal; engine tracing for vLLM 0.31.0 and SGLang 0.5.22 or newer behind the host's `observability.tracing.engines: on`, loopback only, with the engines' tracing options owned and their variables reserved (amending ADR 0014 §8); zero retention keeps engine tracing off (§8.2, §10, §13.1, §13.3, §15.1, §17, §20, T48).
- 2026-10-28, [ADR 0038](design/adr/0038-tensorrt-llm-engine.md) (implementation landing; owner decisions of 2026-10-27): TensorRT-LLM's `trtllm-serve` as a native engine, kind `tensorrt-llm`, restart-only on one GPU, one process with MPI pinned, no idle signal, the KV pool rendered from the grant, `engine_config.tensorrt-llm.llm_api_options` with reserved keys refused (§1.1 R01, §9.4, §20, T49).
- 2026-10-22, [ADR 0033](design/adr/0033-lmcache.md) (implementation landing; owner decisions of 2026-10-21): LMCache, a private loopback KV cache server per deployment instance in host RAM, on by default for vLLM 0.32.0 and SGLang 0.5.22 or newer, with the deployment fields `lmcache`, `lmcache_pool` and `retention`, the host settings `lmcache` and `retention`, zero data retention, and the effective salt sent in place of the caller's `cache_salt` (§7.4, §8.2, §9.1, §9.2, §10, §12, §15.1, §20, T45).
- 2026-10-22, [ADR 0032](design/adr/0032-cancelled-request-settlement.md) (implementation landing): on SGLang 0.5.22 with one tokenizer worker a chat request carries Keystone's request ID as `rid` (also through a host's ingress), and a cut one is aborted by that ID and settles on its own final output read whole within the stream idle bound from the abort; instances whose held requests alone fill a deployment's limit restart, journaled as `instance_restarted_for_held_requests`, and their verified exit settles them (§10, §13.1, §20 T17).
- 2026-10-21 (owner decision, for 0.1.7): a client that disconnects from a non-streamed request (a collected chat completion or a decision) cancels its engine request, closing the engine connection, directly and through a host's ingress; the request is `cancelling` and settles by the rule of ADR 0032's owner decision 6 (§10, T17, T43).
- 2026-10-21 ([ADR 0032](design/adr/0032-cancelled-request-settlement.md), owner decision 6): the engine's idle reading settles a `cancelling` request only if the engine answered it before the cancellation (an output event, or a complete error answer); any other settles on its instance's verified exit at the next stop or restart, drains do not wait for it, and status counts the two kinds apart (§10, T17).
- 2026-10-21, [ADR 0030](design/adr/0030-decision-models.md) §6 amendment (owner decision): vLLM stays refused for `api: decisions` on every version, measured live: vLLM 0.32.0 serves `/v1/systemone` but reads Clef and Clef-Flash from their text output instead of their decision head; it is admitted once a release uses these models' decision heads. vLLM 0.32.0 is verified for chat (§15.1, T43).
- 2026-10-21, [ADR 0031](design/adr/0031-custom-engines.md) (implementation landing; amendment A1): custom engines, profiles of kind `custom` registered with `engine add --custom` from a host-approved manifest into `custom-engines.yaml` beside `engines.yaml`, custom/fixed recipes whose flags Keystone does not validate, `restart_only`, on one machine, with `resources` required and the host capability `custom_engines` (§8.2, §9.4, §15.1); on an engine with no idle signal a `cancelling` request settles only on its instance's verified exit at the next stop or restart, and drains do not wait for it (§10); conformance row T44 (§20).
- 2026-10-19 (owner decision): the caller's optional `X-Request-Id` (fixed format, echoed, never forwarded or persisted) and `X-Keystone-Request-Id` on every inference answer, the first lease's ID or a fresh ULID; both in the router's role logs for the request. A decision's answer carries `keystone.metrics` (§10, T17, T19, T21, T43).
- 2026-10-18 (owner decision, measured live): a completed answer reaches the client before its request-lease close is committed, and the request's in-flight slot is released only after the close; a standalone role commits its request ledger with SQLite `synchronous=NORMAL`, while the server keeps `FULL` for every write (§10, T17; [ADR 0002](design/adr/0002-persistence.md) amendment).
- 2026-10-17 (found live): an engine's complete error answer (HTTP 5xx other than 503 with a JSON object body) is relayed as 502 `engine_error` with the engine's message and leaves the request `cancelling` until engine quiescence, instead of uncertain for the life of the session (§10, T17).
- 2026-10-17, [ADR 0030](design/adr/0030-decision-models.md): decision models, a deployment's `api` (`chat` or `decisions`), refused on an engine, topology, residency or parser it cannot use, and the host capability `decisions` (§15.1, §16, T43); `POST /v1/systemone` for decisions deployments, its closed request contract, completion evidence, the `api_mismatch` refusal and `keystone.api` in `/v1/models` (§10, T43); readiness of a model that generates no text is a fixed well-formed decision, and its wake check compares probabilities within 0.05 (§6.1).
- 2026-10-09, [ADR 0029](design/adr/0029-llamacpp-engine.md): llama.cpp's `llama-server` as the fourth engine, `restart_only`, one model per deployment (§1, §9.4, T42).
- 2026-10-05, [ADR 0028](design/adr/0028-multi-node-engine-groups.md): multi-node engine groups for vLLM, SGLang and TensorFold (§11, §15, §16.4, §20).
- 2026-09-25, [ADR 0019](design/adr/0019-discrete-gpu-and-network-endpoint.md): discrete NVIDIA GPUs as `device` memory domains with the host-RAM park tier, one GPU per model picked by Keystone, and the inference listener on all interfaces behind its key (§6.2, §7.2, §13.3, §15.1, §15.2, §16.2, §16.5, T26, T37).
- 2026-10-01, [ADR 0023](design/adr/0023-tensorfold-engine.md): TensorFold as the third engine, `restart_only`, registered with `engine add` (§1, §9.3, §9.4, T41).
- 2026-10-01, [live follow-ups](specs/2026-10-01-live-followups-design.md): Hugging Face link chains (ADR 0014 A5), a role with no engine (§8, T02, ADR 0018 A2), upstream cancel on client hang-up (§10, T17).

### Sources

Original project source: the owner's `keystone-initial-design.md` revision 0.1 and the design decisions that followed it. Primary documentation below was inspected on September 10, 2026. It is live/unversioned documentation; implementers must recheck against pinned builds. No inference was executed on the owner's machines while this specification was prepared.

- **[S1]** vLLM, Sleep Mode — levels, startup prerequisites, explicit restoration: <https://docs.vllm.ai/en/latest/features/sleep_mode/>.
- **[S2]** vLLM, Security — development-mode warning and endpoint exposure: <https://docs.vllm.ai/en/latest/usage/security/>.
- **[S3]** SGLang, SGLang for RL Systems — memory release/resume and weight updates: <https://docs.sglang.io/docs/advanced_features/sglang_for_rl>.
- **[S4]** NVIDIA, DGX Spark Hardware Overview — unified system memory: <https://docs.nvidia.com/dgx/dgx-spark/hardware.html>.
- **[S5]** vLLM, Engine Arguments — cache/memory parameter scope: <https://docs.vllm.ai/en/latest/configuration/engine_args/>.
- **[S6]** vLLM, KV Offloading Usage Guide — offload connectors and storage tiers: <https://docs.vllm.ai/en/latest/features/kv_offloading_usage/>.
- **[S7]** LMCache, Configuration Reference — service capacity and isolated quotas: <https://docs.lmcache.ai/mp/configuration.html>.
- **[S8]** gRPC, Core Concepts — bidirectional streaming: <https://grpc.io/docs/what-is-grpc/core-concepts/>.
- **[S9]** gRPC, Authentication — TLS and client authentication: <https://grpc.io/docs/guides/auth/>.
- **[S10]** vLLM, Parallelism and Scaling — API-facing and headless multi-node deployment: <https://docs.vllm.ai/en/latest/serving/parallelism_scaling/>.
- **[S11]** SGLang, HiCache Best Practices — private host tiers and external storage scope: <https://docs.sglang.io/docs/advanced_features/hicache_best_practices>.

**Handoff rule:** implement the declared contracts, report unsupported combinations, and retain operational evidence. Do not convert design sketches, upstream endpoints, or previous conversational performance examples into claims of working functionality.
