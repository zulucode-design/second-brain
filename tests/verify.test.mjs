import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const repo = fileURLToPath(new URL('..', import.meta.url));
const windows = process.platform === 'win32';
const FORMS = 'docs/agents/defects/forms.json';
const [HERE, ELSEWHERE] = windows ? ['test@windows:', 'test:'] : ['test:', 'test@windows:'];
const pass = (text = '') => `node -e "console.log('${text}')"`;

/** A project whose steps are one-line commands, so verify runs for real and in a second or two. */
function makeProject(t, { git: withGit = true, scripts = {} } = {}) {
  const root = mkdtempSync(join(tmpdir(), 'second-brain-verify-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const environment = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('GIT_') && !['CI', 'NODE_TEST_CONTEXT'].includes(name)));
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
    guard: pass(), check: pass(), test: JSON.parse(readFileSync(join(repo, 'package.json'), 'utf8')).scripts.test,
    'test:rust': pass(['test a::it_is_kept ... ok', 'test a::it_panics - should panic ... ok', 'test a::it_waits ... ignored, needs a server', 'test a::twice ... ok', 'test b::twice ... ignored', 'test a::shared ... ignored', 'test result: ok. 5 passed; 0 failed; 3 ignored;', 'test result: ok. 1 passed; 0 failed; 0 ignored;'].join('\\n')),
    'lint:rust': pass(), build: pass(), ...scripts,
  } }));
  // pnpm leaves these behind on its first run.
  put('.gitignore', 'node_modules\npnpm-lock.yaml\n');
  put('src/a.ts', 'one');
  put('node_modules/a.txt', '');
  put('tests/a.test.mjs', `import test, { describe } from 'node:test';
test('it holds', () => {});
test('it is skipped', { skip: process.platform }, () => {});
test('it gives up', (t) => t.skip());
test('it is planned', { todo: true }, () => {});
for (const name of []) test('it is not registered', () => {});
describe('a group', () => { for (const name of ['one']) test(\`\${name}: it ends\`, () => {}); });
describe('another', () => { describe('inner', () => { test('it is not registered', () => {}); }); test('it waits', { skip: true }, () => {}); });
test('it waits', () => {});
`);
  // Namesakes of tests elsewhere that did not run or were skipped.
  put('tests/b.test.mjs', "import './nested/a.test.mjs';\nimport test from 'node:test';\ntest('shared', () => {});\ntest('it is skipped', () => {});");
  put('tests/nested/a.test.mjs', "import test from 'node:test';\ntest('it is not registered', () => {});");
  const cite = (...by) => put(FORMS, JSON.stringify({ forms: [{ id: 'race/a', block: { by } }, { id: 'race/b', merged_into: 'race/a' }] }));
  cite(HERE + 'tests/a.test.mjs > it holds');
  for (const name of ['verify.mjs', 'passed-tests.mjs']) cpSync(join(repo, 'scripts', name), join(root, 'scripts', name));
  const commit = () => { git('add', '-A'); git('commit', '-qm', 'x'); };
  if (withGit) { git('init', '-q'); commit(); }
  const records = () => {
    try {
      return readdirSync(join(root, '.git/sb-verify')).map((name) => JSON.parse(readFileSync(join(root, '.git/sb-verify', name), 'utf8')));
    } catch {
      return [];
    }
  };
  return { git, put, cite, commit, records, verify: (args = [], env = {}) => run(process.execPath, ['scripts/verify.mjs', ...args], env) };
}

test('a passing run is recorded for the code, and a commit of documents keeps it', (t) => {
  const { put, commit, records, verify } = makeProject(t);
  assert.equal(verify(['--has']).status, 1);
  const run = verify();
  assert.equal(run.status, 0, run.stdout + run.stderr);
  const [record] = records();
  assert.deepEqual(record.steps.map(({ name, exit }) => [name, exit]), [['guard', 0], ['check', 0], ['test', 0], ['test:rust', 0], ['lint:rust', 0], ['build', 0]]);
  assert.deepEqual([record.passed, record.dirty, record.platform], [true, false, process.platform]);
  assert.deepEqual(record.steps[2].tests, { passed: 7, failed: 0, skipped: 3 });
  assert.deepEqual(record.steps[3].tests, { passed: 6, failed: 0, skipped: 3 });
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

test('a run beside this one cannot answer for its tests', (t) => {
  // While the first run is between its tests and the look at their names, another one passes the test that it skipped.
  const command = JSON.parse(readFileSync(join(repo, 'package.json'), 'utf8')).scripts.test;
  const { put, cite, commit, verify } = makeProject(t, { scripts: { test: `${command} && node beside.mjs` } });
  put('tests/a.test.mjs', "import test from 'node:test';\ntest('it runs', () => {});\ntest('it holds', { skip: !process.env.BESIDE }, () => {});");
  put('beside.mjs', `import { spawnSync } from 'node:child_process';
if (process.env.BESIDE) process.exit();
const env = { ...process.env, BESIDE: '1' };
delete env.SB_PASSED_TESTS;
const { status } = spawnSync(process.execPath, ['scripts/verify.mjs', '--tests'], { env });
const plain = spawnSync('pnpm run test', { shell: true, env });
process.exit(status || plain.status);`);
  cite(HERE + 'tests/a.test.mjs > it holds');
  commit();
  const run = verify();
  assert.equal(run.status, 1, run.stdout + run.stderr);
  assert.match(run.stdout, /rests on tests that did not pass here:\n {2}race\/a/);
});

test('nothing is recorded for code that the steps did not see as it is', (t) => {
  const write = (text) => `node -e "require('fs').writeFileSync('src/a.ts', '${text}')"`;
  const taken = makeProject(t, { scripts: { check: write('two'), build: write('one') } });
  assert.match(taken.verify().stdout, /nothing recorded/, 'an edit taken back before the end');
  assert.deepEqual(taken.records(), []);

  const inOneStep = makeProject(t, { scripts: { check: `${write('two')} && ${write('one')}` } });
  assert.match(inOneStep.verify().stdout, /nothing recorded/, 'an edit made and taken back during one step');
  assert.deepEqual(inOneStep.records(), []);

  const swap = `node -e "const f = require('fs'); f.renameSync('src', 'node_modules/src'); f.mkdirSync('src'); f.writeFileSync('src/a.ts', 'two'); f.rmSync('src', { recursive: true }); f.renameSync('node_modules/src', 'src')"`;
  const moved = makeProject(t, { scripts: { check: swap } });
  assert.match(moved.verify().stdout, /nothing recorded/, 'a folder moved away and back during one step');
  assert.deepEqual(moved.records(), []);

  const hidden = makeProject(t);
  for (const [flag, back] of [['--assume-unchanged', '--no-assume-unchanged'], ['--skip-worktree', '--no-skip-worktree']]) {
    hidden.git('update-index', flag, 'src/a.ts');
    hidden.put('src/a.ts', 'two');
    assert.match(hidden.verify().stdout, /nothing recorded/, flag);
    hidden.put('src/a.ts', 'one');
    hidden.git('update-index', back, 'src/a.ts');
  }
  assert.deepEqual(hidden.records(), []);

  const packages = makeProject(t);
  packages.put('.gitignore', 'node_modules\n');
  packages.put('pnpm-lock.yaml', 'lockfileVersion: 9.0\n');
  packages.commit();
  packages.put('node_modules/.pnpm/lock.yaml', 'lockfileVersion: 8.0\n');
  assert.match(packages.verify().stdout, /nothing recorded, because node_modules/);
  assert.deepEqual(packages.records(), []);
});

test('Markdown beside the code and scripts under docs/ count as code', (t) => {
  const { put, commit, verify } = makeProject(t);
  assert.equal(verify().status, 0);
  for (const path of ['tests/fixtures/note.md', 'src-tauri/test-fixtures/a.md', 'docs/reports/evidence/run.mjs']) {
    put(path, 'x');
    commit();
    assert.equal(verify(['--has']).status, 1, path);
    assert.equal(verify().status, 0);
  }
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

test('every test the list rests on must pass in the run, and on the system it names', (t) => {
  const { cite, commit, records, verify } = makeProject(t);
  const good = ['tests/a.test.mjs > it holds', 'tests/a.test.mjs > it waits', 'tests/a.test.mjs > a group > one: it ends', 'tests/a.test.mjs > another > inner > it is not registered', 'tests/b.test.mjs > shared', 'tests/nested/a.test.mjs > it is not registered', 'tests/b.test.mjs > it is skipped', 'a::it_is_kept', 'a::it_panics', 'a::twice'].map((name) => HERE + name);
  cite(...good, `${ELSEWHERE}it is not here`, 'gate:review');
  commit();
  assert.equal(verify().status, 0);
  assert.equal(verify(['--has']).status, 0);
  // The code is the same, so the record stays, and a later list is held against it.
  const bad = [
    ...['it is skipped', 'it gives up', 'it is planned', 'it is not registered', 'it ends', 'a group', 'another > it waits', 'shared'].map((name) => `tests/a.test.mjs > ${name}`),
    'a::it_waits', 'a::shared', 'b::twice', 'b::it_is_kept', 'it holds', 'shared', 'twice', 'it_is_kept',
  ];
  for (const name of bad) {
    cite(...good, HERE + name);
    commit();
    const has = verify(['--has']);
    assert.equal(has.status, 1, name);
    assert.ok(has.stdout.includes(`race/a: ${HERE}${name}\n`), has.stdout);
  }
  cite(...bad.map((name) => HERE + name));
  const run = verify();
  assert.equal(run.status, 1);
  for (const name of bad) assert.ok(run.stdout.includes(`race/a: ${HERE}${name}\n`), name);
  assert.equal(records()[0].passed, true, 'the code did pass, so a corrected list needs no new run');
  assert.equal(verify(['--tests']).status, 1);
  cite(...good);
  const tests = verify(['--tests']);
  assert.equal(tests.status, 0, tests.stdout + tests.stderr);
  assert.doesNotMatch(tests.stdout, /verify: (?:guard|build|recorded)/);
});

test('a test name that reads like a group stops the run', (t) => {
  const { put, commit, records, verify } = makeProject(t);
  for (const [group, title] of [['a', 'b > it holds'], ['a >', 'it holds'], ['a', '> it holds'], ['a', '>']]) {
    put('tests/c.test.mjs', `import test, { describe } from 'node:test';\ndescribe('${group}', () => { test('${title}', () => {}); });`);
    commit();
    const run = verify();
    assert.equal(run.status, 2, title);
    assert.ok(run.stderr.includes(`rename the test ${JSON.stringify(['tests/c.test.mjs', group, title])}`), run.stderr);
  }
  assert.deepEqual(records(), []);
});

test('a run whose tests cannot be read proves nothing', (t) => {
  for (const scripts of [{ test: 'node --test tests/a.test.mjs' }, { 'test:rust': pass('ok') }]) {
    const { records, verify } = makeProject(t, { scripts });
    assert.equal(verify().status, 2);
    assert.deepEqual(records(), []);
  }
});
