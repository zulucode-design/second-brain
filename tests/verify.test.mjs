import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const script = fileURLToPath(new URL('../scripts/verify.mjs', import.meta.url));
const pass = (text = '') => `node -e "console.log('${text}')"`;

/** A project whose steps are one-line commands, so verify runs for real and in a second or two. */
function makeProject(t, { git: withGit = true, scripts = {} } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'second-brain-verify-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const environment = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('GIT_') && name !== 'CI'));
  const run = (command, args, env = {}) => spawnSync(command, args, { cwd: root, encoding: 'utf8', env: { ...environment, ...env } });
  const git = (...args) => {
    const result = run('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', '-c', 'commit.gpgsign=false', ...args]);
    assert.equal(result.status, 0, result.stderr);
  };
  const put = (path, text) => {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  };
  put('package.json', JSON.stringify({ private: true, scripts: {
    guard: pass(), check: pass(), test: pass('# pass 7\\n# fail 0\\n# skipped 1'),
    'test:rust': pass('test result: ok. 5 passed; 0 failed; 2 ignored;\\ntest result: ok. 1 passed; 0 failed; 0 ignored;'),
    'lint:rust': pass(), build: pass(), ...scripts,
  } }));
  // pnpm leaves these behind on its first run.
  put('.gitignore', 'node_modules\npnpm-lock.yaml\n');
  put('src/a.ts', 'one');
  cpSync(script, join(root, 'scripts/verify.mjs'));
  const commit = () => { git('add', '-A'); git('commit', '-qm', 'x'); };
  if (withGit) { git('init', '-q'); commit(); }
  const records = () => {
    try {
      return readdirSync(join(root, '.git/sb-verify')).map((name) => JSON.parse(readFileSync(join(root, '.git/sb-verify', name), 'utf8')));
    } catch {
      return [];
    }
  };
  return { put, commit, records, verify: (args = [], env = {}) => run(process.execPath, ['scripts/verify.mjs', ...args], env) };
}

test('a passing run is recorded for the code, and a commit of documents keeps it', (t) => {
  const { put, commit, records, verify } = makeProject(t);
  assert.equal(verify(['--has']).status, 1);
  const run = verify();
  assert.equal(run.status, 0, run.stdout + run.stderr);
  const [record] = records();
  assert.deepEqual(record.steps.map(({ name, exit }) => [name, exit]), [['guard', 0], ['check', 0], ['test', 0], ['test:rust', 0], ['lint:rust', 0], ['build', 0]]);
  assert.deepEqual([record.passed, record.dirty, record.platform], [true, false, process.platform]);
  assert.deepEqual(record.steps[2].tests, { passed: 7, failed: 0, skipped: 1 });
  assert.deepEqual(record.steps[3].tests, { passed: 6, failed: 0, skipped: 2 });
  assert.equal(verify(['--has']).status, 0);

  put('docs/a.html', 'x');
  put('README.md', 'x');
  commit();
  assert.equal(verify(['--has']).status, 0);
  put('src/a.ts', 'two');
  commit();
  assert.equal(verify(['--has']).status, 1);
});

test('a failing step stops the run, and its record does not pass', (t) => {
  const { records, verify } = makeProject(t, { scripts: { check: 'node -e "process.exit(3)"' } });
  assert.equal(verify().status, 1);
  const [record] = records();
  assert.equal(record.passed, false);
  assert.deepEqual(record.steps.map(({ name }) => name), ['guard', 'check']);
  assert.equal(verify(['--has']).status, 1);
});

test('uncommitted code is checked and never recorded, and an uncommitted document does not matter', (t) => {
  const { put, commit, records, verify } = makeProject(t);
  put('src/new.ts', 'x');
  const run = verify();
  assert.equal(run.status, 0);
  assert.match(run.stdout, /nothing recorded/);
  assert.deepEqual(records(), []);
  commit();
  put('docs/notes.md', 'x');
  assert.equal(verify().status, 0);
  assert.equal(records().length, 1);
});

test('without git history only CI may leave the guard out, and it says so', (t) => {
  const { verify } = makeProject(t, { git: false, scripts: { guard: 'node -e "process.exit(1)"' } });
  const ci = verify([], { CI: 'true' });
  assert.equal(ci.status, 0, ci.stdout + ci.stderr);
  assert.match(ci.stdout, /guard skipped[^\n]*job `guards`/);
  assert.match(ci.stdout, /verify: build/);
  assert.equal(verify().status, 2);
  assert.equal(verify(['--hass']).status, 2);
});
