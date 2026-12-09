import { existsSync } from 'node:fs';
import { join } from 'node:path';
import { defineRouteMiddleware } from '@astrojs/starlight/route-data';
import { RELEASE_SITE_URL } from '../site.config.mjs';

// A new guide has no released counterpart yet. Keep its own canonical rather
// than directing readers or crawlers to a missing page on the release site.
export const onRequest = defineRouteMiddleware(({ locals }, next) => {
  const { id, head } = locals.starlightRoute;
  const path = id === '404' ? '404.html' : `${id}/`;
  const file = path.endsWith('/') ? `${path}index.html` : path;
  if (existsSync(join(process.env.CAPYCTL_RELEASE_DIST, file))) {
    const canonical = head.find(({ tag, attrs }) => tag === 'link' && attrs.rel === 'canonical');
    canonical.attrs.href = `${RELEASE_SITE_URL}/${path}`;
  }
  return next();
});
