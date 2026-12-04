// #383: the install target comes from releases/latest, never from the CLI's
// workspace version. A local build without a tag lets the installer find it.
export function edition(settings, tag, next) {
  if (tag && !/^v\d+\.\d+\.\d+$/.test(tag)) throw new Error(`expected a stable release tag, got ${tag}`);
  if (settings.publish && !tag) throw new Error('CAPYCTL_RELEASE_TAG is required for publication');
  const root = settings.siteUrl;
  const label = next ? 'Next · Unreleased docs' : tag ? `Latest release · ${tag}` : 'Local docs preview';
  const link = next ? { label: tag ? `Read ${tag} docs` : 'Read release docs', url: `${root}/docs/` }
    : { label: 'Next (unreleased)', url: `${root}/next/docs/` };
  return { tag, next, label, link, siteUrl: next ? `${root}/next` : root,
    base: next ? `${settings.base}/next` : settings.base, ref: next || !tag ? 'main' : tag };
}
