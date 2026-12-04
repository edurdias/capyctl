import { example } from './lib/cli-tools.mjs';
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { cliPage } from './lib/cli-page.mjs';
import { DOCS_BANNER } from '../site.config.mjs';

const repo = join(dirname(fileURLToPath(import.meta.url)), '..', '..');
const raw = example('cli_reference');
const file = join(repo, 'site', 'src', 'content', 'docs', 'docs', 'reference', 'cli.md');
mkdirSync(dirname(file), { recursive: true });
writeFileSync(file, cliPage(raw, { banner: DOCS_BANNER }));
console.log('generated CLI reference');
