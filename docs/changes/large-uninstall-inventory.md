# Status: Remove installations with large receipts — 2026-12-04 (branch `fix/install-uninstall-inventory-bound`)

A completed SGLang installation had 101,627 manifest entries. Its uninstall preview stopped at 100,000 and reported an unknown outcome even though it had deleted nothing. I aligned both walks with the receipt's one-million-entry ceiling (SPEC §15.3; ADR 0044 §5). The preview's time allowance scales with the inventory. Confirmed removal has no clock deadline. The host keeps the complete JSON inventory and sends its location and a bounded summary. Confirmation checks the inventory again and does not follow symlinks or cross filesystems.

The T57 regression exercises preview and removal with 100,001 empty files and a link to an unrelated file. Before this fix, the preview failed with the old traversal error. CPU and Fake-engine tests are not qualification; the large native installation still needs a live uninstall check.

I also kept the verified directory identity outside the installation. The host checks the device, inode and, when available, the directory's birth time. After an interruption, a new confirmation can remove the remaining files without releasing the charge or relying on a partly deleted job record.

# Release note: Fixes

- **Large engine installations can be removed.** Uninstall previews now report the entry count, bytes, top-level directories and the location and checksum of the full host inventory. If the inventory changes, confirmation stops before deleting anything.
- **Interrupted removals can be resumed.** Preview the same installation again and confirm the new digest. CapyCTL refuses to remove a replacement directory or cross into a mounted filesystem.
- **A busy installation lock no longer looks like an active deployment.** If another operation holds the lock, CapyCTL reports `installation_busy`. Wait and retry; there is no need to unregister an engine.
- Uninstall reports `operation_not_found` for a preview cancelled before installation. Missing installation records no longer appear as a generic filesystem error.
