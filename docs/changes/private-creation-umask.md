# Status: Private creation does not depend on umask — 2026-12-03 (branch `fix/private-dirs-umask`)

I addressed issue #370 under SPEC §§13.3, 15.2 and T02–T04/T37. I create missing registration, database, secret-key and default model directories with private permissions at creation, including missing parents. I create new database files and model-source metadata with owner-only permissions. I set the installer's public umask before extracting its archive so installed support files have the same permissions with restrictive or permissive caller settings.

I preserve existing-installation handling: database and secret-key parents still tighten their leaf to 0700; registration parents and model-source files and directories keep their existing permissions. Role initialization still refuses unsafe existing state without changing it. Standalone startup retains its existing state-root permission repair. Missing standalone/server state parents and host identity bootstrap were already private on main; I retain those paths rather than replacing them.

I retain reuse of downloaded models between deployments and roles under the same account. ADR 0014 §7 requires protection against other-user writes and current-account ownership of fetched manifests; it does not define writable cross-user source-store sharing. New source locks and verification markers are therefore 0600, while existing store permissions and reads remain compatible.

I added child-process permissive-umask regression coverage for private creation, including a real first CLI start with absent state-root parents under umask 002. I made the engine-cache symlink target and checkpoint hub test fixtures explicitly private, so their assertions no longer depend on the invoking umask. CPU and Fake-engine tests are not qualification. No live engine check is needed for this filesystem-only change.

I ran formatting, warnings-denied clippy and the touched crates' all-target tests. The first test run lacked the preflight suite's supported scratch setting; all other targets passed, and all 53 preflight tests passed after I supplied protected scratch. The full documentation site check passed, including its voice gate. Installer tests passed under all three supported shells, including extraction with caller umasks 000 and 077.

# Release note: Fixes

- **First-run private files and directories.** CapyCTL creates its private directories and files with explicit permissions even when the calling shell allows group or other access. Existing installation permission handling is unchanged. Installer support files keep their intended public permissions even with a restrictive shell umask.
