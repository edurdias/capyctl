# ADR 0048 — An advance answer for start admission

**Status:** Accepted (owner decision, 2026-12-03: independent one-deployment admission answers, not a jointly resident set; show estimates and use declared resources, without importing another machine's measurements).
Owner decision 2026-12-04: scheduled for 0.4.0 (accepted earlier that day for 0.3.0).
**Amends if accepted:** SPEC §§6.4, 7.3, 14, 15.3 and 17 (read-only live admission explanation).
**Related:** [Issue 363](https://github.com/edurdias/capyctl/issues/363), [ADR 0007](0007-phase-aware-resource-admission.md), [ADR 0014](0014-deployment-engine-configuration.md), [ADR 0017](0017-version-skew-and-capability-gating.md), [ADR 0040](0040-web-ui.md), [ADR 0047](0047-held-standalone-start.md).

## Context

A user who runs the standalone role under a supervising process needs to ask whether an accepted deployment can start beside current residents, without first changing the machine. I also want an operator to see the estimated loading peak before the first local startup measurement, so they can plan an uncontended first start or declare an honest resource contract.

Useful checks already exist:

- `capyctl validate config --file deployment.yaml --host host.yaml --json` resolves offline and reports effective resources, startup provenance and device/host quantities (`crates/capyctl-cli/src/validate.rs:358–432,557–624`). It does not read live residents or physical availability. Unknown checkpoint sizes stay unknown; a host document is not a memory observation.
- `POST /management/v1/deployments/check` checks a draft with exactly one of `yaml` or `config`. Its vocabulary is `fits|needs_room|does_not_fit|unknown`, with reason, limit, estimates and per-host results (`crates/capyctl-management/src/check.rs:146–154,181–305,308–336`). It pins/sizes sources, can contact hosts and does not use the accepted deployment's startup identity. It is not a strict no-effect admission query.
- Deployment status exposes the selected startup reservation and provenance, not necessarily the original estimate before measurement or whole-host substitution (`crates/capyctl-store/src/ordinary_lifecycle/startup.rs:695–952`). Load/queue metrics answer a different question.

`startup_requires_empty_host` predates 0.2.0; 0.2.0 adds the independent host-RAM treatment for discrete GPUs. For replaceable/default sizing with no matching measurement, if the estimated loading peak exceeds the managed limit but steady state fits, startup substitutes the entire managed limit in the relevant unified/system-RAM domain (`startup.rs:435–469,490–524`). Placement then requires no competing managed ledger owner (`crates/capyctl-scheduler/src/placement.rs:365–381`). This is not a statement that every unmeasured model needs a solo start, that operating-system processes disappear, or that oversized device memory can be clamped into fitting a GPU. Physical-free-memory admission still applies.

The governing requirements are [SPEC §§7.2–7.3, 13.2 and 15.3](../../SPEC.md): preserve unknowns, account for every retained owner, use conservative transition peaks, and do not release uncertain charges. A preview must explain those rules without becoming another way around them.

## Decision

### 1. Extend the check service, not Start's mutation path

I propose these read-only management queries and CLI commands:

```text
GET /management/v1/deployments/<id>/admission
GET /management/v1/deployments/admission
capyctl check deployment MODEL [--json]
capyctl check deployments [--json]
```

Use the existing management authentication/read boundary and check-service vocabulary. Resolve a CLI name to the accepted deployment ID and revision. These commands query a running role; they do not initialize an offline role or open/migrate its state themselves. `validate config --file … --host …` remains the offline document check. The draft `POST .../check` keeps its existing source-pinning contract and is not relabelled side-effect-free.

The query reports both the ordinary Start decision and a separate **with-eviction projection**. It does not require an `--evict` flag to disclose the latter and cannot submit an eviction. I choose `check`, not `start --dry-run`, so the guarantee does not depend on skipping selected branches of request journaling and operation creation.

### 2. One shared pure admission evaluator

Refactor the actual Start pipeline to collect immutable input facts, call **one pure evaluator**, then apply its plan only in the real mutation path. The query calls that same evaluator with the same facts. Do not implement a second estimator or approximate scheduler in `check.rs`.

The input binds accepted deployment/revision and intended transition, eligible hosts/devices, current generations and boot authority, frozen profile/configuration, checkpoint/weight facts, measurement evidence, limits, ledger owners, policy restrictions, current operations and physical observations with timestamps. Startup evidence selection, whole-host substitution, placement ordering, resource/physical admission and the current eviction selector all belong in the shared evaluation. Database lookups prepare facts; the pure function performs no I/O. Real Start repeats evaluation with its fresh transactional inputs and uses its existing epoch/precondition checks before reserving or arming. Query evaluation never acquires that authority.

Capture one coherent read snapshot of ledger, policies, revisions and published observations. Reuse already collected physical observations within the same freshness bounds as Start. Do not ask a host to produce missing facts, refresh a sample, resolve a reference, hash a checkpoint or measure anything. Include snapshot/session identity and observation ages. Across hosts this is a consistent controller view of independently timestamped evidence, not simultaneous physical measurement. If revision/evidence cannot be read consistently or observations are stale, report unknown; do not quietly mix snapshots.

**No changes means:** no reservation, request/operation/audit-journal entry, generation or epoch change, lease, dispatch change, cache mutation, eviction, download, source pin/digest/sizing job, installation check, engine import, build, launch or hidden measurement. Routine HTTP access logs and ordinary background observations may continue independently; the query must not trigger them as lifecycle work or count a check as model activity. Missing facts remain unknown, even when today's draft check could fetch them. No approval or special desktop capability can turn this GET into a mutation.

### 3. Results retain the existing vocabulary and the exact reason

Return `api_version`, snapshot ID/time, deployment ID/revision, intended transition/target instances, overall `verdict` and `admitted_now: true|false|null`. Preserve real Start semantics for a deployment with several instances: show each relevant planned transition and the same aggregate success/refusal as Start, not a simplified new-instance fit. If already recorded running or blocked on cleanup, say so using the ordinary closed refusal; do not label an impossible fresh Start admitted merely because its memory fits.

Use the existing fit words:

| Verdict | Meaning |
|---|---|
| `fits` | The same Start evaluation admits now without eviction. `admitted_now: true`. |
| `needs_room` | Current occupants prevent admission, but the shared eviction evaluation can produce a permitted release plan. `admitted_now: false`. |
| `does_not_fit` | A known refusal remains even after allowed releases, including nonreleasable ownership or a policy/authorization gate. `admitted_now: false`. |
| `unknown` | Required evidence is missing, stale or inconsistent. `admitted_now: null`. |

Never collapse the exact refusal into an empty `reason` merely because the verdict is `needs_room`. `reason` is the same closed typed code as real admission, with separate structured operands and bounded operator text. Preserve `host_ineligible`, `max_per_host`, `host_occupied`, `device_conflict`, `insufficient_capacity`, `invalid_footprint`, `startup_requires_empty_host` and the ordinary feature/physical gates, including `device_unobserved` and `host_capability_missing:<name>`. Use their existing deterministic precedence and retain every candidate's reason when the top-level result is `no_host_fits`. Do not parse human diagnostic strings back into codes. Evidence gaps use closed query codes `admission_evidence_missing`, `admission_evidence_stale` or `admission_snapshot_changed`, with named missing fields. New boot-authority refusal is `startup_held` if ADR 0047 is accepted.

For each candidate host, device set and physical memory domain return:

- Profile/executable/build identity, host/device IDs, resident owner IDs/names and retained state; include parked, uncertain, starting and independent cache owners, not only serving models.
- `estimated_startup_bytes`: the **raw pre-measurement, pre-substitution** loading peak, estimate rule/version, weight-size source/bytes or unknown, and `steady_bytes`. Report host RAM and each GPU/unified domain separately. A conservative estimate is not an observed peak or an upper-bound guarantee.
- `selected_startup_bytes` and provenance (declared resources, explicit startup, matching measurement, default estimate or whole-host substitution), measurement evidence identity/version and named nonmatch reason. Keep an oversized raw estimate visible when the selected reservation is only the managed limit.
- Managed/category limits, candidate transition charge, already-held bytes, candidate's replaced parked charge, observed physical available bytes, free reserve, timestamp/age and per-domain shortfall. Never double-count the candidate's old parked reservation; ledger fit and physical headroom remain separate results.
- `requires_empty_host`, all blocking owners and the reason each must release or cannot release. For whole-host exclusion a remaining one-byte managed owner still blocks: a zero arithmetic shortfall is not permission to start.
- `fits_if_released` and `with_eviction.admitted_now: true|false|null`, closed reason, ordered victims/actions and predicted released/remaining charge per domain. The former is a hypothetical capacity result; the latter uses the real `--evict` policy. State any dependence on future verified cleanup and fresh physical observations.

For the solo-first-start case, show the estimated host loading peak, host managed limit, steady charge, selected whole-domain reservation, and **every** owner that must clear. Existing `--evict` stops releasable victims for this case rather than simply parking them (`crates/capyctl-store/src/ordinary_lifecycle/switching.rs:1449–1481`). An explicit-activation, warm-retained, uncertain or otherwise nonreleasable owner must remain a blocker under the same rules as Start. Never claim an eviction succeeded or release a shared cache merely because its client is a victim.

`with_eviction.admitted_now: true` means a legal Start-with-eviction plan exists **at this snapshot**, not that future cleanup or physical availability is proven. Report null where freed physical bytes cannot be established, rather than subtracting ledger reservations from a free-memory sample as though they were the same measurement. A known release plan and its assumptions are useful even when ultimate physical admission is unknown.

Text and JSON show the same decision and quantities. JSON numbers are bytes with nullable unknowns, never placeholder zero. Text follows SPEC §7.2's units so small shortfalls do not round away. GET returns HTTP 200 for an evaluated positive, negative or unknown result; ordinary authentication, malformed/not-found and internal errors retain their HTTP errors. CLI exits 0 when every checked ordinary Start is admitted, 6 for any indeterminate ordinary-Start result, otherwise the existing mapped refusal exit (4 for resource admission). An unknown with-eviction projection alone does not change that exit. For multiple definite refusals, choose the first in deployment-ID order; preserve every per-deployment result. No arbitrary human explanation becomes a new error-code vocabulary.

### 4. All-deployments is not a joint-set planner

`check deployments` evaluates each deployment independently against the **same** captured current snapshot. It can answer which individual Starts would now be refused; several `fits` rows do not imply those models can all be resident together.

I do **not** propose a multi-deployment hypothetical form in this release. “Could these three be resident together?” has at least two different meanings: final steady-state fit and an ordered sequence of loading peaks, perhaps requiring temporary solo starts. A sound set planner would need explicit ordering, simulated reservations, per-host choices and failure/cleanup assumptions. Returning three independent yeses as a joint yes would be wrong. Operators can use the per-model estimates to plan, then check again before each actual Start; no command here promises a complete co-residency plan.

### 5. Expose estimates before local measurement without importing evidence

Add `startup.estimate` to accepted-deployment status and the query; keep today's `startup.bytes/provenance` and device/host selected-reservation semantics unchanged. The estimate carries the raw per-domain arithmetic and input provenance independently of `startup.measured[]`. Reuse the same estimator in offline validation when its inputs are known. If weights are not locally sized or checkpoint metadata is missing, show declared values and unknown derived figures; do not download, scan or launch to improve the answer. Thus the estimate is available before a startup measurement when sizing facts exist, without inventing a number when they do not.

Today's reusable measurement identity is versioned and bound to checkpoint content digest, host name/hardware/environment fingerprints and inventory digest, logical domains, physical GPU UUID/product and rank order, tensor-parallel width, engine/executable/registered build, arguments/environment/CUDA home, custom/native/line configuration, memory/engine settings and ready allocations, API, residency, LMCache and retention choices (`crates/capyctl-store/src/ordinary_lifecycle/startup.rs:48–204`). Matching maxima may be reused across deployment/revision boundaries within that identity, host, width and domain. Deployment name alone is neither sufficient nor required. Legacy evidence version zero, missing identity facts and drafter configurations are not reusable.

There are limits even to that identity: its registered build label is not an observed installation-content hash; driver versions are not inputs on this path. A GPU product/hardware class match on another machine is therefore **not** sound authority to lower this host's reservation. Do not rewrite foreign host/device identities, relabel an estimate as a local measurement or add an authoritative import command here.

I recommend the narrower existing mechanism: declare an honest conservative **`resources` cold-phase budget in the deployment or recipe**, informed by this estimate and operator measurements, with normal provenance. `crates/capyctl-config/src/effective/startup.rs:129–148,294–309` excludes that explicit contract from replaceable-default measurement/whole-host fallback, but it still must pass capacity and physical admission. Declaring the same oversized estimate can produce ordinary insufficient capacity; inventing a lower budget is not a remedy. Setting only a GPU startup figure may leave independent host RAM default-sized. An uncontended first local start remains the recommended way to obtain reusable local evidence.

Foreign observations may inform the operator's conservative declaration but are not imported into `startup.measured[]`. An eventual operator-confirmed import would need hardware class plus exact engine build/content, driver/toolchain and workload identity, versioned provenance, explicit mismatches and local validation; I do not recommend adding that larger authority in this release. An advisory estimate format could preserve provenance without lowering admission automatically, but is not required for this query.

## What the operator sees

**Illustrative proposed output; quantities are invented to explain the interface, not measurements:**

```text
$ capyctl check deployment chat
chat: needs_room — startup_requires_empty_host
Host RAM loading estimate: 80 GiB (default estimate; no matching local measurement)
Host RAM managed limit: 64 GiB; steady charge: 24 GiB
Selected startup reservation: 64 GiB (solo first start)
Other managed owners: small-chat 12 GiB, embeddings 4 GiB
Both owners must stop and be verified released; parking is not enough.
With --evict: a permitted stop plan exists for both owners.
Physical admission after cleanup: unknown; a fresh reading is still required.
Snapshot only. Nothing was reserved, stopped or started.
```

```json
{
  "verdict": "needs_room",
  "admitted_now": false,
  "reason": "startup_requires_empty_host",
  "domain": "system",
  "estimated_startup_bytes": 85899345920,
  "managed_limit_bytes": 68719476736,
  "selected_startup_bytes": 68719476736,
  "requires_empty_host": true,
  "blocking_owners": ["small-chat", "embeddings"],
  "with_eviction": {"plan_available": true, "admitted_now": null}
}
```

This abbreviated illustrative JSON omits identities, timestamps and domain operands required in a real response. `plan_available` distinguishes a permitted release plan from proven final physical admission. The corresponding exit is 4: ordinary Start is refused, even though the with-eviction projection has an unknown component.

```text
$ capyctl check deployments
Each row is an independent Start against snapshot view-9, not a joint plan.
chat          needs_room   startup_requires_empty_host
embeddings    fits        —
```

## Consequences and verification

The answer is for this instant, with no reservation. A concurrent Start, inference wake, policy change, stale observation, hold or resource use outside CapyCTL can change it immediately. Estimates can miss first-start peaks and compilation overhead; a passed query is neither successful initialization nor model qualification. Real Start remains authoritative and must recheck. Existing draft fit checks and offline validation retain their distinct meanings.

New routes and additive status fields ship in a minor release under ADR 0017 §2, not a patch. The evaluator uses existing controller facts for standalone and server-plus-hosts; no new host request is necessary. Older peers with absent/stale data yield unknown, or their existing capability/upgrade refusal, never a guessed yes. Clients must detect route/field support; 404/absent fields from an older role mean unsupported, not refusal-free admission. No schema change or host command encoding change is required by this query; the shared evaluator must preserve existing journal digests and absence encoding.

Implementation acceptance must tag parity tests T14/T16/T30: identical pure inputs produce the same query and Start admission/eviction plan for declared, measured, default and whole-host budgets, separate host/device domains, parked/uncertain/cache owners and nonreleasable victims. Tag T08/T24 for existing lifecycle/cleanup refusals; T18/T23 for version/auth boundaries; T01/T03 for unknown offline inputs. Assert zero changes to reservations, request/operation/audit journals, epochs, generations and dispatch, and zero source/provider/host/engine invocations. Include multi-candidate reasons, stale evidence, simultaneous-start invalidation, no-measurement estimates and the independent-not-joint all-deployments form. CPU and Fake-engine tests are not qualification. This design PR changes no admission code and qualifies no engine.

## Alternatives considered

- **`start deployment --dry-run`:** familiar spelling, but easy to accidentally enter mutation/journal paths. A separate check command and GET make the no-effect boundary explicit; an alias is unnecessary here.
- **Only the existing draft fit check or offline validation:** neither selects accepted-deployment evidence against current residents with the exact Start reason; draft pinning also violates this query's strict no-effect contract.
- **A second explanatory estimator:** arithmetic and eviction policy would drift from actual admission. One shared pure evaluator is a condition of acceptance.
- **Reserve briefly, then roll back:** still changes admission and can block another Start or leave a durable operation; it is not a query.
- **A joint resident-set answer now:** loading order and peak reservations make steady-fit arithmetic insufficient. Individual snapshots are useful without pretending to solve that scheduling problem.
- **Import another machine's startup measurement:** same GPU class is not the current identity and does not establish equivalent peaks. Explicit conservative resource declarations are narrower and already understood.

## Owner approval questions

1. Approve the `check deployment(s)` GET surface rather than a Start dry-run alias?
2. Approve independent all-deployments results with no joint-set planner?
3. Approve unknown results rather than fresh host/source work, and separately qualified eviction projections?
4. Approve explicit conservative `resources` contracts and local first-start measurement instead of authoritative foreign-measurement import?

## Owner decisions, 2026-12-04

I retain the accepted one-deployment admission answer: several independent “yes” answers do not promise joint residency. I show estimates and use declared resources rather than importing another machine's measurements.
