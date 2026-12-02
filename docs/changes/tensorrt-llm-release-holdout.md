# Status: TensorRT-LLM held out of 0.2.0 — 2026-11-30 (branch `fix/tensorrt-llm-release-holdout`)

ADR 0038 remains Accepted, amended by the owner's decision of 2026-11-11,
confirmed 2026-11-30. TensorRT-LLM is unavailable in 0.2.0 and returns in
0.2.x; its implementation and stored/protocol engine kinds are retained
(SPEC R01, §9.4, T49).

CapyCTL requires TensorRT-LLM's single-process mode. In 1.2.1 and 1.4.0rc3,
its `/metrics` leaves iteration statistics empty, so the KV pool cannot be
proven. Readiness and single-process ownership requirements are not relaxed.

Registration, explicit local-engine settings, deployment admission and
launch refuse `engine_unavailable_in_release:tensorrt_llm` before probes,
fingerprinting or writes. Custom versions and deep-park requests cannot
bypass the holdout. Detection and the interactive picker omit it. Existing
profiles in `engines.yaml` and host `runtime_profiles` are skipped at start,
publication and reload with a warning naming the profile and
`capyctl engine remove <name>`; other profiles continue. Saved files are not
rewritten. A deployment naming a held-out profile receives the same reason.
The web refusal vocabulary explains the reason and recovery.

T49 tests cover the refusal and skip boundaries and historical decoding;
retained low-level tests continue to exercise the implementation. CPU and
Fake-engine tests are not native-engine qualification. The TR rows still
gate the future return.

The new remote-host regression initially failed because the skipped-profile
warning omitted the typed holdout reason. The warning now distinguishes the
release holdout from an unknown engine kind.

The remote-host fixture now uses the complete profile emitted by engine
registration, keeping every skip, reload and available-engine assertion and
the existing connectivity bound. The earlier hand-built profile omitted
required typed fields, so publication failed when resource-policy preparation
reached validation first. Host and server logs remain in failure diagnostics.
Invalid policy publications name the validation code and field, without values;
the host reflects only the bounded, printable publication-refusal prefix
from its authenticated controller.

T03/T34/T49 regressions freeze the default registered and golden-fixture vLLM
profile shapes emitted by v0.1.12 and candidate 5879015f. Both contain
`revision`, `args`, `env` and `log_policy`, and are tested with resource policy
present and absent. The incomplete fixture is not evidence of release skew.
The pre-existing conditional validation remains characterized, not repaired:
without a policy an incomplete profile is accepted; with a valid policy the
same profile is refused at its missing typed field. CPU and Fake-engine
tests are not qualification.

This corrects the already assembled 0.2.0 notes: TensorRT-LLM's place in the
release is no longer undecided, and the implemented engine path is not
available in 0.2.0. Per the change-file and release-assembly rules, this
correction is recorded here rather than editing the assembled notes.

Store schema v66 retains the authenticated source publication separately
from the filtered approved publication. This preserves the refusal reason
for a saved profile name without making that profile runnable. The wire
engine kind remains unchanged.

# Release note: New features

- **TensorRT-LLM is unavailable in 0.2.0 and returns in 0.2.x.** This
  supersedes the earlier note describing its release status as undecided.
  Its required single-process mode leaves `/metrics` iteration statistics
  empty in 1.2.1 and 1.4.0rc3, preventing KV-pool proof. Registration,
  configuration, deployment admission and launch refuse
  `engine_unavailable_in_release:tensorrt_llm`. Saved profiles are skipped
  with a named warning; other engines continue. Use another engine in
  0.2.0. The implementation and stored/protocol values remain readable.
  Store schema v66 preserves the authenticated source publication separately
  from the runnable approved profiles, so later deployment attempts retain
  the same refusal reason.
- **Host publication refusals identify the invalid field.** A host reconnecting
  after a refused resource policy reports its validation code and field instead
  of only saying that the controller closed the session.
