# Status: SGLang startup and registration corrections — 2026-11-30 (branch `port/sglang-live-fixes`)

ADR 0030 §6 and ADR 0036 §2: SGLang decision heads may resolve their native execution mode without failing `effective_args_mismatch`. CapyCTL pins `is_embedding=True` only for embeddings deployments. Extra arguments cannot select that mode, and explicit embeddings still reject native mode drift. The decision regression failed before the correction in both released and newer argument layouts; all 59 mapper tests pass afterward. ADR 0017's layout replacements and protected frontend controls remain intact.

The verified SGLang list remains 0.5.20 and 0.5.21. Version 0.5.23 is not added. CPU and Fake-engine tests are not qualification. A decision model on SGLang 0.5.23 must still reach Ready and answer its fixed decision readiness request in a live row.

# Release note: Fixes

- Fix SGLang decision-model startup when the checkpoint selects its native embedding execution mode; the deployment still serves the decisions API.
