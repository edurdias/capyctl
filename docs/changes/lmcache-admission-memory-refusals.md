# Status: LMCache first starts fit the managed limit; memory refusals name their figures — 2026-12-10 (branch `fix/lmcache-admission-and-memory-refusals`)

Fixes #456 and #457, found during the live vLLM 0.35.0 / LMCache 0.6.0rc1
rows on a discrete-GPU machine (one 16 GiB card, 64 GiB of RAM; ADR 0034,
"Live rows on 2026-12-09", "Found on the way, not changed here").

- **Solo first start with LMCache (#456, part 1).** An unmeasured first start
  whose placeholder does not fit beside its LMCache charge used to reserve the
  whole managed limit for the engine and the LMCache charge on top, so it was
  refused by construction (`needs 39.9 GiB of system memory, above its whole
  30.6 GiB limit`). The engine now reserves the limit less the LMCache charge
  on that domain, so the pair is the whole limit (owner decision 2026-09-23,
  ADR 0033 §6). The rule is applied wherever the solo first start is judged:
  placement and its preview (the prospective charge), the accepted start (the
  charge frozen with its binding) and `status` (`startup.host_bytes`). When
  even the steady footprint cannot fit beside the LMCache charge, the start is
  refused as above its whole limit, as before.
- **Parked limit with `host_backed` and LMCache (#456, part 2).** The derived
  `parked_limit` stays a quarter of host memory: ADR 0025 §1 and its
  amendment of 2026-10-06 fix that default as an owner decision, and nothing
  in SPEC §7 or ADR 0033/0034 sizes it for the LMCache server. Instead, the
  refusal now names the setting and the value that holds the park (below).
  Not changed, for the owner: the default residency (SPEC §6.2, "host_backed
  when its weights copy plus the engine's host overhead fits the system
  domain's parked room") does not count the LMCache server that stays charged
  while parked, so a deployment that states no residency can still get
  `host_backed` and then fail every park on default limits.
- **Memory refusals name their figures (#457).** A park refused by the parked
  limit (`park_parked_capacity`, `ResourceError::CategoryLimit`) now gives the
  host, the domain, the need, what other parked instances hold, the limit, and
  the setting with the smallest value that holds it, e.g. `host local needs
  24.5 GiB of system memory parked, above its whole 15.3 GiB parked limit
  (raise host.resource_policy.memory.system.parked_limit to at least
  25078MiB)`; on an enrolled host the domain's own `parked_limit`, on a card
  that its limit is derived. The host-KV limit reads the same way. A capacity
  refusal now says how much of the need is LMCache's (`needs 15.0 GiB of gpu0
  memory (512 MiB of it for LMCache), above its whole 14.7 GiB limit`), and
  on an enrolled host names `system memory` rather than the raw ledger key
  `host/<n>:<host>/domain/system`. The admission rules are unchanged; only the
  words are new (SPEC §14).
- **Documentation.** The [errors reference](../guide/errors.md) and the
  [standalone parked limit](../operations/configuration.md#standalone-parked-limit)
  quote the new texts.

Tests, each failing before the change and passing after:

- `a_solo_first_start_leaves_its_lmcache_charge_room_under_the_limit` in
  `crates/capyctl-store/src/ordinary_lifecycle/lmcache_tests.rs` (T45 T14 T23);
- `a_park_refused_at_the_default_parked_limit_is_admitted_when_it_is_raised`
  in `crates/capyctl-store/src/ordinary_lifecycle/park_tests.rs` (extended to
  assert the refusal's words);
- `a_category_refusal_names_the_limit_and_its_setting` in
  `crates/capyctl-scheduler/tests/resource_properties.rs` (T23 T26, with the
  live row's 24.49 GiB against 15.31 GiB);
- `a_need_above_the_whole_limit_names_the_setting_and_no_eviction_helps` in
  `crates/capyctl-scheduler/src/placement.rs` (the enrolled host's domain and
  the LMCache device allowance on a 16 GiB card).

CPU and Fake-engine tests are not qualification. Live check still owed: on
the 16 GiB discrete-GPU machine with default memory limits, start the vLLM
0.35.0 / LMCache 0.6.0rc1 `host_backed` deployment for the first time and
confirm it is admitted with engine and LMCache charges summing to the managed
limit; then park it and confirm the refusal names
`host.resource_policy.memory.system.parked_limit` with a value that, once
set, admits the park.

# Release note: Fixes

- **A model with LMCache now starts for the first time on default memory
  limits.** A first start that runs alone because its startup peak is not yet
  measured used to reserve the whole managed limit and LMCache's memory on
  top, so it was always refused; it now leaves LMCache's share inside the
  limit. Memory refusals now say which host and memory, how much is needed,
  the limit, and the setting to change: a park refused by the parked limit
  names `parked_limit` and the value that holds it, a capacity refusal says
  how much of the need is LMCache's, and a host of several names its memory
  as `system` rather than an internal key.
