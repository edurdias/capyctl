# Status: SGLang startup and registration corrections — 2026-11-30 (branch `port/sglang-live-fixes`)

ADR 0030 §6 and ADR 0036 §2: SGLang decision heads may resolve their native execution mode without failing `effective_args_mismatch`. CapyCTL pins `is_embedding=True` only for embeddings deployments. Extra arguments cannot select that mode, and explicit embeddings still reject native mode drift. The decision regression failed before the correction in both released and newer argument layouts; all 59 mapper tests pass afterward. ADR 0017's layout replacements and protected frontend controls remain intact.

ADR 0018 and SPEC §9.1: registration and launch/Park capability probes receive the profile's selected `CUDA_HOME`, while retaining their cleared environment and Python `-I -S -B` isolation. Registration now lives in the shared host-administration path, so the correction applies to both CLI and management registration. The admission regression reported missing deep parking before the fix; the registration regression saved the selected toolkit but incorrectly disabled deep parking. Tests cover selected and absent toolkits and SGLang 0.5.22/0.5.23.

ADR 0033 §11 and SPEC §8.2: external cache linker enable, backend and configuration controls are reserved, including abbreviated extra arguments and generic host approval. These optional destinations do not become required fields on older engines. The linker regressions failed before the correction in Rust and in both Python argument layouts, then passed afterward; all 61 mapper tests pass. The removed `speculative_skip_dp_mlp_sync` extra already produced `invalid_extra_args` on this base, so only its missing regression test was added. The installation recipe now pins noneditable SGLang 0.5.23 with tracing and torch-memory-saver 0.0.10, without changing version verification. Main's stronger frontend, HTTP app and gRPC controls are preserved, not duplicated.

SPEC §4.2 and ADR 0017: enrolled-host registration accepts bounded printable ASCII build fingerprints, including spaces, while profile names remain strict identifiers. The editable display-fingerprint regression failed before the correction and passes afterward; empty, oversized and control-character fingerprints still refuse registration. Existing `installation_unsupported` negotiation and editable-install refusal are unchanged. A live editable-install row must reach the negotiated refusal before any engine starts, rather than repeatedly failing registration.

The verified SGLang list remains 0.5.20 and 0.5.21. Version 0.5.23 is not added. CPU and Fake-engine tests are not qualification. A decision model on SGLang 0.5.23 must still reach Ready and answer its fixed decision readiness request in a live row.

On a newer GPU architecture, live registration and admission probes must report `core`, `deep_park`, `metrics` and `observation` with the selected toolkit, followed by the serving and park/wake rows. An import-only probe is not lifecycle qualification.

# Release note: Fixes

- Fix SGLang decision-model startup when the checkpoint selects its native embedding execution mode; the deployment still serves the decisions API.
- Fix false SGLang missing-capability reports by using the selected CUDA toolkit for registration and admission probes without inheriting the ambient environment.
- Refuse SGLang external cache linker overrides even with host approval, and document the unverified noneditable 0.5.23 installation recipe.
- Let enrolled hosts register printable SGLang display fingerprints so editable installations reach the existing early refusal instead of an authorization loop.
