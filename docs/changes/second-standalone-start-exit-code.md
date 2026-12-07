# Status: Standalone ownership-conflict refusal exit code (#407) — 2026-12-05 (branch `fix/second-standalone-start-exit-code`)

Starting a second standalone role against a state directory already owned by a
running standalone role now returns a named `controller_owned` refusal with exit
code 6 (`ExitCode::UNRECONCILED`, matching SPEC §13.2 and preflight's held-lock
refusal) in both text and JSON output, with a hint to use the existing role or
choose a different state directory.

- Keeps the early-lock ordering from #361 so the second start never acquires
  ownership, exits the running role, or mutates state.
- Distinguishes held-lock contention (`WouldBlock` -> `controller_owned`, exit
  6) from unsafe state paths (`PermissionDenied` -> `invalid_config`, exit 2)
  and genuine unexpected lock I/O failures on prepared state (`internal`, exit
  13).
- Verified with unit tests in `capyctl-cli` and integration tests in
  `crates/capyctl-cli/tests/startup_ownership.rs`. CPU and Fake-engine tests are
  not native engine qualification.

# Release note: Fixes

- **Standalone startup ownership conflict.** Starting a second standalone role
  on a state directory already owned by a running role now reports
  `controller_owned` (exit 6) with a hint to use the existing role or choose a
  different state directory, instead of `internal` (exit 13).
