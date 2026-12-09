#!/usr/bin/env bash
# #383: build the release's site, not main's site with older Markdown.
# Existing 0.2 tags predate editions. Give only those checkouts the publishing
# tools and the neutral landing layout. Never take a guide, page list, sidebar,
# landing component, fixture, installer or CLI definition from main.
set -euo pipefail
release=${1:?pass a checkout of the published tag}
if [[ ! -f "$release/site/scripts/lib/edition.mjs" ]]; then
  cp --parents site/site.config.mjs site/src/layouts/Landing.astro \
    site/scripts/{sync-docs,gen-cli,gen-hero,check-commands,check-hero}.mjs \
    site/scripts/lib/{edition,settings,sync,cli-tools}.mjs site/tests/settings.test.mjs "$release"
  # This tagged component had a literal source link. Keep its own product text.
  sed -i "s@/blob/main/@/blob/${CAPYCTL_RELEASE_TAG:?}/@g" "$release/site/src/components/landing/Platforms.astro"
fi
