# Status: Reported operator rough edges — 2026-12-02 (branch `fix/reported-rough-edges`)

I corrected the diagnostics reported by a user in #341–#344 for 0.2.0, following SPEC §§6.3–6.4, 7.2, 10 and 14, ADR 0021's text/JSON contract and ADR 0031's custom-program confirmation rule. Memory formatting, bound errors, deadline errors and lifecycle refusals now identify the quantities, fields or states an operator can act on. Admission comparisons, the one-hour deadline cap, failed-deployment retention, cancellation accounting and no-replay rules are unchanged. Stop waiting is explicitly refused before submission because cleanup on an unavailable host has no fixed completion bound; the error gives the asynchronous stop and status commands and exits nonzero.

Regression tests failed before the production changes: the 43 MiB warning printed zero GiB, bound errors pointed only to `resource_policy`, forwarded deadlines returned 500 or untyped stream errors, removal rejected `--yes` and removed without noninteractive consent, repeated starts reported retained ownership, and failed names had generic conflicts. The tests cover formatting boundaries and unchanged numeric output, every existing resource-control bound, deadline stages and local/enrolled response paths, default-no terminal confirmation, scriptable refusal and lifecycle recovery. CPU and Fake-engine tests are not qualification. No GPU sizing or native-engine qualification is claimed or required for these message corrections.

# Release note: Fixes

- **Readable memory quantities:** small shortfalls use MiB, KiB or bytes instead of zero GiB, and headroom warnings give the current managed-limit adjustment; reported by a user (#341).
- **Actionable configuration errors:** resource-control validation names the field, supplied value and allowed range or relationship; reported by a user (#342).
- **Typed request deadlines:** forwarded requests that miss their deadline return `deadline_exceeded` with HTTP 504 before headers, or a typed error on an already-open chat stream, without releasing uncertain work or replaying it; reported by a user (#343).
- **Stop-wait guidance:** `stop deployment --wait` refuses before submitting, explains asynchronous stopping and gives the status command, with a nonzero exit; reported by a user (#344).
- **Consistent engine consent:** removal accepts `--yes`, otherwise asks on a terminal and refuses without one, like custom-engine registration; ordinary built-in add still needs no custom-program consent; reported by a user (#344).
- **Integral memory hints:** fractional-byte quantities suggest an integral-MiB alternative computed from the value, without silently rounding allocations; reported by a user (#344).
- **Accurate repeated-start refusal:** an already-running deployment is identified as already running rather than needing runtime cleanup, in text and JSON; reported by a user (#344).
- **Retained-name recovery:** a name held by an earlier failed deployment is identified with commands to retry, replace or delete the existing deployment; reported by a user (#344).
