import { execFileSync } from 'node:child_process';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const repo = fileURLToPath(new URL('../../../', import.meta.url));
const options = { cwd: repo, encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] };

// Pages builds both examples once per checkout and passes their directory.
// An ordinary local build runs them with Cargo in the current checkout.
export function example(name, ...args) {
  return process.env.CAPYCTL_SITE_EXAMPLES
    ? execFileSync(join(process.env.CAPYCTL_SITE_EXAMPLES, name), args, options)
    : execFileSync('cargo', ['run', '--quiet', '--locked', '--offline', '-p', 'capyctl-cli', '--example', name, '--', ...args], options);
}

export function cliBinary() {
  if (process.env.CAPYCTL_SITE_BINARY) return process.env.CAPYCTL_SITE_BINARY;
  const build = execFileSync('cargo', ['build', '--quiet', '--locked', '--offline', '-p', 'capyctl-cli', '--bin', 'capyctl', '--message-format=json'], { ...options, maxBuffer: 64 << 20 });
  const bin = build.split('\n').filter(Boolean).map(JSON.parse)
    .find((m) => m.reason === 'compiler-artifact' && m.target?.name === 'capyctl' && m.executable)?.executable;
  if (!bin) throw new Error('cargo did not report the capyctl binary');
  return bin;
}
