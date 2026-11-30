# Status: Empty model-source files and actionable failures — 2026-11-30 (branch `fix/model-source-io-error`)

ADR 0008 and SPEC §§7.3 and 13.3: an empty file in a pinned remote repository is now created and synced before its digest is verified and it is renamed into place. Previously the resume shortcut treated a missing empty partial file as complete, so renaming it failed and retained the source reservation. An offline empty-repository regression reproduced that failure before the fix; coverage includes empty repository and HTTP files, nested names, retained accounting, and safe diagnostic transport.

Source failures now include the failed operation, a repository-relative file or store-relative object, and a closed OS or HTTP error category. This detail travels through host evidence, persisted deployment status, logs and CLI output without raw error messages, absolute account paths, credentials or signed URLs. The existing closed reason and reservation rules are unchanged. Older hosts may still report a reason without detail.

A bounded local check reproduced the original failure with a pinned public repository before any weight transfer, without starting an engine. CPU and harmless-executable tests are not engine qualification; no model was loaded. An engine qualification run on the affected architecture remains separate from source materialization.

# Release note: Fixes

- **Remote downloads accept empty files.** A pinned repository containing an empty file no longer fails while renaming a nonexistent partial file. Source failures now explain the operation, relative object and safe error category in status, logs and the CLI.
