// Website spec, Landing page 1 and Technical approach: the hero's
// `capyctl list deployments` table is produced by the CLI's own table code at
// build time, never typed by hand.
import { example } from './lib/cli-tools.mjs';
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const repo = join(dirname(fileURLToPath(import.meta.url)), '..', '..');
const data = join(repo, 'site', 'src', 'data');
const table = example('hero_table', join(data, 'hero-deployments.json'), join(data, 'hero-hosts.json'));
if (!/^NAME\s/.test(table)) throw new Error(`unexpected table output:\n${table}`);
const file = join(repo, 'site', 'src', 'generated', 'hero-table.txt');
mkdirSync(dirname(file), { recursive: true });
writeFileSync(file, table);
console.log('generated hero table');
