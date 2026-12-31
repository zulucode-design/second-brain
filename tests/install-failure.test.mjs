import assert from 'node:assert/strict';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { delimiter, join } from 'node:path';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const repo = new URL('../', import.meta.url);
const repoPath = fileURLToPath(repo);

test('pnpm install fails when the prepare svelte-kit sync fails', async () => {
  const packageJson = JSON.parse(await readFile(new URL('package.json', repo), 'utf8'));
  assert.match(packageJson.scripts.prepare, /^svelte-kit sync && /);

  const fixture = await mkdtemp(join(tmpdir(), 'second-brain-install-failure-'));
  try {
    await writeFile(
      join(fixture, 'package.json'),
      JSON.stringify({ private: true, scripts: { prepare: packageJson.scripts.prepare } }),
    );
    // `svelte-kit sync` loads the Vite config, which holds the SvelteKit config, so a config that
    // throws makes the prepare script fail.
    await writeFile(
      join(fixture, 'vite.config.js'),
      "throw new Error('INTENTIONAL_SYNC_FAILURE');\n",
    );

    // Windows names the variable `Path`; setting a second, differently cased key would leave the
    // child to pick one of the two.
    const pathKey = Object.keys(process.env).find((key) => key.toUpperCase() === 'PATH') ?? 'PATH';
    // On Windows pnpm is a `.cmd` shim, which only a shell can start. The command goes to the shell
    // as one string, because passing an argument array with `shell: true` is deprecated (DEP0190).
    const result = spawnSync('pnpm install --offline', {
      cwd: fixture,
      encoding: 'utf8',
      shell: true,
      env: {
        ...process.env,
        [pathKey]: `${join(repoPath, 'node_modules', '.bin')}${delimiter}${process.env[pathKey] ?? ''}`,
      },
    });

    assert.ifError(result.error);
    assert.notEqual(result.status, 0, 'install must propagate prepare failure');
    assert.match(`${result.stdout}\n${result.stderr}`, /INTENTIONAL_SYNC_FAILURE/);
  } finally {
    await rm(fixture, { recursive: true, force: true });
  }
});
