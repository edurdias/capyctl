# Status: Restore live-qualification owner decisions — 2026-11-30 (branch `docs/restore-live-approvals`)

I restored the dated owner approvals and safety rules without replacing the newer
working agreement, phase, neutral-publication rule or November 19–30 approvals.
The source commits on the old live branch are:

- `917b666c`: November 10 host A engine/LMCache tuples, idle-host priority,
  extraction-tree noninterference and GPU-less-only control roles on busy host B.
- `ae544203`, `d429d83c`, `b06d21c5`: November 10 one-GPU rental environments,
  A100 substitution and later RTX PRO 6000 session, $20 caps, supervised deletion,
  measurement scope and optional TensorFold 0.6.6 baseline.
- `440824db`, `c1b52640`: November 11 separate preserving-sleep vLLM/LMCache
  test environments on the rental and host A, built against their own torch.
- `f1508884`: November 11 tracing, SDK-free, observational and tooling rental
  environments; vLLM-only EM6 scope, now an accepted ADR 0036 amendment and
  reflected in SPEC §20/T47's live supplement. The endpoint requirements stay.
- `2fb7feea`, with the setup/receipt detail in `f14bd19d`: November 12 bounded
  test-only dependency exception, exact pins and constraints, and receipt limits.
- `c2c168b8`: approvals recorded as November 13 for host A tracing/EM6/editable
  environments and the maintainer's discrete-GPU laptop LMCache environments.
- `2fb7feea`: November 12 exact native TensorFold topology refusal codes in
  ADR 0028 and ADR 0039, including TF4.

I kept rental entries historical and session-scoped, separate from the completed
single-L40S check already recorded on main. I kept both conflicting A100 RAM
statements (160 GB in the old AGENTS.md and 118 GiB in its harness README),
explicitly unresolved. I separated the historical TensorRT-LLM 1.4.0rc3 approval
from current approvals: the November 11 holdout, confirmed November 30, permits
no installation. I preserved the separately approved extraction work alongside
the live-qualification noninterference rule.

I added the November 30 owner decisions: two-host TensorFold rows may use host B
with host A once host A is free; every live run guards against independently
started GPU work on host A and isolates both state and its model-source store.

I confirmed the refusal codes in main's
`capyctl_config::effective::native_topology_refusal`, its caller
`resolve_effective_with_checkpoint`, and
`capyctl_config::topology::MULTI_GPU_UNSUPPORTED`; the existing
`native_refusals_carry_their_codes` test asserts both prefixes. This was source
inspection, not execution. The documentation gates are `scripts/check-name.sh`
and `scripts/test-assemble-changes.sh`; no build or live run is part of this
change. CPU and Fake-engine tests are not qualification; approvals and setup
smoke do not establish engine qualification. Live rows remain owed. ADR 0034,
ADR 0038 and the TensorRT-LLM rows are unchanged.

# Release note: none
