# Releasing

Only the owner publishes a release. Contributors and automation stop at a draft.

## Publishing the documentation

After publishing, check which tag GitHub marks as latest and start the site
workflow **from `main`**, even for a patch cut from `release/0.2`:

```bash
gh api repos/edurdias/capyctl/releases/latest --jq .tag_name
gh workflow run site.yml --ref main
```

Check the [published tag](https://edurdias.github.io/capyctl/release-tag.txt)
and the [install guide](https://edurdias.github.io/capyctl/docs/install/).
Both should name that tag. The hourly site check compares the tag and
the [Next commit](https://edurdias.github.io/capyctl/next/commit.txt) with
GitHub's latest release and the tip of `main`. It rebuilds if either differs.
This also works for releases cut from branches that predate the workflow.

When publishing a patch for an older minor after a newer minor is out, untick
**Set as the latest release** (or pass `--latest=false` to `gh release edit`).
Otherwise both the site and the installer will switch back to the older minor.

For a correction to released product documentation, fix it on `main`, backport
it to the release branch and publish the next patch. Re-running the workflow
does not change an immutable tag or publish a release branch's unshipped work.
Backport this site's workflow and its build scripts to each maintained release
branch: a pull request into `release/*` needs them for the site check. Backport
checks build the proposed guides but do not deploy them.

## Release steps

1. **Bump the version.** On a branch, set `version` in the workspace
   `Cargo.toml`, run `cargo update -w` so `Cargo.lock` follows, and update any
   documented version examples.

   Then fold the pending change files into the status runbook and the release
   notes. Pull requests do not edit either; each adds a file under
   `docs/changes/` ([format](../changes/README.md)) with a status entry and a
   release note. Preview, then assemble:

   ```bash
   scripts/assemble-changes.sh --dry-run <version>
   scripts/assemble-changes.sh <version>
   ```

   This puts every status entry at the top of
   `docs/runbooks/f2-current-status.md`, newest first (by when its file landed
   on `main`), appends every release note to its section of
   `docs/operations/release-notes-<version>.md` (creating the file, or a
   section it lacks, when needed) and removes the change files, keeping
   `docs/changes/README.md`. A malformed change file stops the run before
   anything is written; fix it and run again. Read the assembled notes as a
   whole: order the sections, merge repeated ones, drop the `Unreleased.`
   line, and commit the result with the version bump.

   Every release, including a release candidate, must carry a remarks section
   near the top of its notes: what someone trying it should know. State the
   behavior that changed, known limits, what is not yet verified live, and
   what to report. Check statements and numbers against the merged changes,
   issues and documentation; distinguish measurements from estimates and
   CPU checks from native qualification.

   Merge the pull request once the verification in `CONTRIBUTING.md` passes.

2. **Build both architectures** from the merged `main`, in one of two ways:
   - Run the **Release build** workflow manually (Actions → Release build → Run
     workflow) with the exact Rust version `rust-toolchain.toml` pins (`1.99.0`
     today). It builds x86_64 and aarch64, checks the archives are reproducible, runs
     `scripts/verify-packaging.sh`, and uploads a `release-assets` artifact
     holding both tarballs, `install.sh` and `SHA256SUMS`. It never publishes.
   - Or build locally on one x86_64 and one aarch64 Linux machine with the same
     Rust version. First build the web UI from the same commit with Node 22
     (`cd web && npm ci && npm run build`); `release.sh` refuses to package
     when `web/dist/index.html` is missing or was built from another commit.
     Then run `packaging/release.sh dist` on each, copy both tarballs and
     their `.sha256` files into one directory with `install.sh`, then run
     `packaging/release.sh --sums <dir>`.

   ADR 0040 §13: `BUILDINFO` records `web_bundle`, the SHA-256 digest of a
   sorted SHA-256 manifest of every file under `web/dist/` (relative paths,
   independent of timestamps). Both builds must embed this same bundle and
   produce byte-identical archives. Development builds without `web/dist/`
   instead serve a small no-UI page; packaging never accepts that substitute.

3. **Run the privacy scan locally.** Hosted runners do not have the private
   denylist, so their packaging check reports the denylist and lab-host checks
   as `SKIP`. Before publishing, run on a maintainer machine that has
   `scripts/private-denylist.txt` and `scripts/live/matrix/hosts.local.env`:

   ```bash
   CAPYCTL_VERIFY_STRICT=1 scripts/verify-packaging.sh <dir>/capyctl-<version>-linux-<arch>.tar.gz
   ```

   The script checks the first tarball it is given and runs its binary, so
   check each architecture on a machine of that architecture (an x86_64
   machine for the x86_64 tarball, an aarch64 one for aarch64), with the
   release's `SHA256SUMS`, `install.sh` and both tarballs in the same
   directory. A `shellcheck` binary in a temporary directory, named by
   `SHELLCHECK=...`, will do on a machine without one. Every check must pass
   with no `SKIP` lines, for both architectures. Remove the denylist copy from
   any machine it was copied to for the check.

4. **Create a draft release** tagged `v<version>` on the release commit and
   upload the two tarballs, their `.sha256` files, `install.sh` and
   `SHA256SUMS`. Its description is the release notes with their links
   pinned to that commit: the notes link to the other documents by relative
   paths, which work in the repository and break on the release page.

   ```bash
   scripts/release-notes-body.sh <version> <release commit> >release-body.md
   ```

   For the 0.2.0 candidates and final release, keep one growing notes file:
   `docs/operations/release-notes-0.2.0.md`. Assemble with `0.2.0` and pass
   `0.2.0` to `release-notes-body.sh`, even when a candidate's tag and installer
   version include an `-rc.N` suffix. Mark candidates as GitHub pre-releases;
   they are not selected by the installer's latest-release lookup. The final
   0.2.0 release extends the same notes rather than starting a second file.

   It prints `docs/operations/release-notes-<version>.md` with every relative
   link made `https://github.com/edurdias/capyctl/blob/<commit>/docs/...`,
   anchors kept, and fails, printing nothing, if a link's file or heading
   does not exist at that commit; fix the notes and run it again. Paste
   `release-body.md` as the description (or pass it with
   `gh release create --draft --notes-file release-body.md`). To correct a
   published release's notes later, run it on the corrected notes with the
   same release commit.

5. **Check it live.** Install from the draft on a real host with
   `install.sh --version v<version>`, start the server and a host
   ([Several machines](../guide/several-machines.md), both on one machine
   works), and run a deployment on a native engine. CPU and Fake-engine tests
   are not qualification; a release is not checked until a native engine has
   served a request.

   A draft is not reachable by `GITHUB_TOKEN` alone: GitHub's release-by-tag
   API returns 404 for a draft, so `install.sh` finds nothing. Either log in
   with `gh auth login` on that host, or download the draft's tarball for the
   host's architecture and `SHA256SUMS` (`gh release download v<version> -p
   ...` on a machine where `gh` is logged in), copy them into one directory on
   the host, and point the installer at it:

   ```bash
   CAPYCTL_INSTALL_BASE_URL=file:///path/to/that/directory \
     sh install.sh --version v<version>
   ```

   The installer still verifies the tarball against `SHA256SUMS`. Use
   `PREFIX=...` to keep the check apart from a capyctl already installed on
   that host.

6. **Publish** the draft with the appropriate latest-release designation. Then
   [publish and check the documentation](#publishing-the-documentation).
