# Status: Remove installations with large receipts — 2026-12-04 (branch `fix/install-uninstall-inventory-bound`)

A completed SGLang installation had 101,627 manifest entries. Its uninstall preview stopped at 100,000 and reported an unknown outcome even though it had deleted nothing. I aligned the inventory and removal walks with the receipt's one-million-entry ceiling and scaled their time allowance to the recorded or observed count (SPEC §15.3; ADR 0044 §5). The host retains a private JSON inventory; the preview sends a bounded summary, not every file. Confirmation checks the inventory digest again and never follows symlinks. A genuine limit refusal names the measured value and limit; an interrupted removal still retains its fence.

The T57 regression exercises preview and removal with 100,001 empty files and a link to an unrelated file. Before this fix, the preview failed with the old traversal error. CPU and Fake-engine tests are not qualification; the large native installation still needs a live uninstall check.

# Release note: Fixes

- **Large engine installations can be removed.** Uninstall previews now report the entry count, bytes, top-level directories and the location and checksum of the full host inventory. If the inventory changes, confirmation stops before deleting anything.
