# CapyCTL website

The project site: a landing page at `/` and the documentation at `/docs/`,
built with Astro and Starlight into a static `dist/`. Node is only needed
here; see `.nvmrc`. Building also needs the Rust toolchain, because the CLI
reference and the landing page's terminal output are generated from the CLI.

```bash
cargo fetch --locked # once: the generators run cargo offline
npm ci
npm run dev          # local preview with live reload
npm run check        # tests, build, link, hero, size and voice checks
CHROME_PATH=/path/to/chrome npm run lighthouse   # after a build
```

Astro's telemetry is turned off in every script.

## Where the content comes from

- `/docs/` pages are synced from `docs/` at build time (`scripts/pages.mjs`
  lists them). Edit the file under `docs/`, never the generated copy under
  `src/content/docs/docs/`.
- `docs/examples/*.yaml` are embedded verbatim on the configuration page.
- An SVG image on a line of its own in a guide page (`docs/guide/*.svg`) is
  embedded inline, so it takes the site's light and dark colours; on GitHub
  the same line shows it as an image, with its own fallback colours.
- The CLI reference is generated from the clap definition
  (`cargo run -p capyctl-cli --example cli_reference`).
- The landing page's `capyctl list deployments` table is rendered by the CLI's
  own table code from `src/data/hero-deployments.json` and
  `src/data/hero-hosts.json` (`cargo run -p capyctl-cli --example hero_table`).
- The docs, sidebar, landing page content, installer and CLI all come from the
  edition's checkout. The install tag for both editions comes from GitHub's
  `releases/latest`, not from either workspace version.
- Command output in the guide is pasted from a real run:
  `node scripts/transcript/capture.mjs ../target/debug/capyctl` runs every
  command the guide shows against a built binary, in private sandbox homes
  under `~/.cache/capyctl-site-docs`, with a stand-in engine
  (`scripts/transcript/fake-vllm.py`) that answers CapyCTL's calls and loads
  nothing. It prints the transcript to copy from; it is not a test of any
  engine. `npm run check` also checks that every `capyctl` command the guide and
  the landing page show exists in the built CLI's `--help`.

## Settings

The [release docs](https://edurdias.github.io/capyctl/docs/) come from the
published tag. [Next](https://edurdias.github.io/capyctl/next/docs/) follows
`main`. `.github/workflows/site.yml` checks both before uploading one Pages
artifact, with a separate search index for each. The release check downloads
the published CLI and verifies its checksum before looking up commands; both
editions generate their CLI reference and hero from their own Rust sources.
For older 0.2 tags, `scripts/prepare-release.sh` supplies the edition labels
and install settings without backporting unreleased product content.

- `CAPYCTL_RELEASE_TAG`: the stable tag for install commands (required for a
  publish build). Without it the local preview's install command gets the latest
  release, and examples that explicitly select a version keep `v<version>`.
- `CAPYCTL_DOCS_NEXT=1`: serve the development edition under `/next/`. Leave
  this unset when building the release checkout.
- `CAPYCTL_RELEASE_DIST`: the release edition's built `dist/` directory. Pages
  passes it to the Next build so a guide links search engines to its released
  counterpart only if that page exists. Next pages always request `noindex`.

Each URL has a production default (`scripts/lib/settings.mjs`):

- `CAPYCTL_SITE_URL`: where the site is served; its path is the base path every
  link is built under.
- `CAPYCTL_INSTALL_URL`: the installer the install command runs. The build copies
  `packaging/install.sh` to `<CAPYCTL_SITE_URL>/install.sh`.
- `CAPYCTL_REPO_URL`: the repository, for links. The installer's own default
  repository must match it.
- `CAPYCTL_PUBLISH=1`: a publish build. It fails when a setting is empty or a
  placeholder, or when the installer downloads from another repository. Any
  other build with such a value shows a preview banner on every page.
- `voice-denylist.local.txt` (not committed): names that must never appear on
  the site, one per line. The configured URLs are exempt.

## Before launch

- Recompute the GPU table (`src/data/gpu.mjs`) against actual weight sizes of
  current models and update `tests/gpu.test.mjs` on purpose.
- Run every command on the landing page and in the guide against the
  release the site documents.
- Settle the remaining open decisions in the website spec: a community link
  and a logo.
