# Status: Host profile display strings — 2026-12-02 (branch `fix/host-profile-version`)

SPEC T03, T26, T29, T34 and T44; ADRs 0017, 0018 and 0031. The `+` version failure reported by a user on 0.1.12 was already fixed on the 0.2.0 line by `5f796949` (PR #314). A transport regression pins the exact reported version through manifest parsing, custom-profile registration and startup/live publication beside two other profiles; it is not described as a failing-on-main reproduction.

New custom manifests use printable ASCII versions, including spaces and `+`, with field, character and rule diagnostics. Frozen registrations and the server reader accept visible Unicode within their existing byte bounds, but reject controls, format characters, invisible characters and non-ASCII separators. Build and measured installation versions share the reader rule. Host parsing, startup and engine-file writes validate publication identifiers, fingerprints, counts and canonical document size locally; startup names the document and field.

Optional diagnostic labels cannot invalidate publication: unsafe process names and device product names become fixed placeholders, unsafe other-role state paths are omitted, and unsafe cgroup paths become a bounded source token in publication and logs. PIDs, measured bytes and totals are retained. This closes a way for a local process to take a host offline through its diagnostic name. Tests cover these producer outputs, the strict server reader, local/server rule agreement, local CLI/start refusals and literal CLI/web rendering.

An older server can still deny a Unicode registration; remove and re-register it with an ASCII version before using that server. A peer bypassing local validation can still lose its whole session for malformed inventory; general per-item rejection is not implemented. Existing identity/protocol, reconciliation and host-wide resource-policy refusals remain fail-closed. CPU and Fake-engine tests are not qualification; no native-engine qualification is claimed.

# Release note: Fixes

- **Host profile and diagnostic text no longer disagree across roles.** Custom versions keep printable punctuation such as `+`; new non-ASCII versions are refused locally with the field and character, while existing visible Unicode registrations remain readable by the new server. Invalid handwritten publication fields fail validation/startup with an explanation. Unsafe process, device and cgroup diagnostic labels are replaced or omitted without losing their memory readings or disconnecting the host.
