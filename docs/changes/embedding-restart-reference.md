# Status: Embedding restart reference checks — 2026-11-30 (branch `port/embedding-restart-reference`)

ADR 0036 §§5–6, EM4 (SPEC T47): an embedding launch records its first reference before becoming Ready. A restarted launch compares a fresh answer against the retained reference before dispatch opens, records a closed `embedding_canary_checked` measurement, and carries the original vector forward on success. A mismatch fails with `wake_mismatch`; accounting is released only after verified cleanup, and uncertainty retains it. The management event stream exposes identifiers, dimensions, distance, tolerance and pass or fail, never vector contents or input text. The web interface shows the comparison in Activity without interrupting subsequent lifecycle events.

The standalone Fake installation now preserves the frozen embeddings API and observes virtual process liveness through its injected tools. Its retained-process fixture agrees with the recorded identities. Extraction models keep their independent first-answer readiness path. Startup-evidence identity and schema 64 are unchanged: cached measurements never authorize Ready (ADR 0014 A24, SPEC §6.1). No migration, acceptance row or protocol field is added.

An administrative stop also interrupts an embedding model's pre-Ready comparison without waiting for its answer (SPEC T10); the model stays closed and its accounting remains until verified cleanup.

Regression coverage checks first recording, passing and failing restart comparisons, dimension mismatch, preservation through reopening, ordering before Ready, management projection and standalone integration. CPU and Fake-engine tests are not native qualification. Live EM4 must show a durable operation-scoped restart verdict before Ready, against the retained pre-stop reference; a mismatch must leave dispatch closed. Native numerical tolerance qualification remains EM3's responsibility.

Offline verification passed: workspace build; the requested seven-package all-target test gate (3,334 distinct tests passed, 2 ignored, excluding one nested child-process summary); workspace all-target clippy with warnings denied; formatting; and all 248 web tests in 16 files.

# Release note: Fixes

- **Embedding models are checked after a restart.** Before serving requests again, a restarted model must match its retained reference vector. The original baseline is preserved, and the event stream reports the comparison without recording vector contents or input text.
