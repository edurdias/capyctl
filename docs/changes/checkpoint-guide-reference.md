# Status: Keep checkpoint guidance free of repository-owner addresses — 2026-12-02 (branch `fix/rc3-compiled-doc-reference`)

The strict local packaging check of the first rc.3 workflow artifact rejected the checkpoint-sizing message's repository URL. The prior candidate's binary did not contain that address. The diagnostic now names "Selecting model source files" and `docs/operations/configuration.md` without embedding the repository owner's address; sizing and file-selection remedies are unchanged. Rust and web vocabulary assertions retain the reference and its position before the remedy.

The fast name check previously covered only the old project name; privacy scanning happened only after packaging, with a private denylist. It now rejects public repository/site URL shapes in Rust, runtime and web application sources without needing private patterns. The guard rejected the original source before the message was corrected. CPU and Fake-engine tests are not qualification; this text-only correction does not qualify a native recipe.

# Release note: Fixes

- **Checkpoint sizing guidance names the documentation without a repository address.** The refusal points to "Selecting model source files" in the configuration guide (`docs/operations/configuration.md`); memory accounting and the file-selection remedy are unchanged.
