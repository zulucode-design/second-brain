import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { changedTests, CRATE, readResults, sharingTests, withoutBroken } from '../scripts/fix-proof/rust.mjs';
import { mentions, missingImport, withoutImport } from '../scripts/fix-proof/script.mjs';

const script = fileURLToPath(new URL('../scripts/fix-proof.mjs', import.meta.url));

/** A repository with one commit on origin/main, whose `add` subtracts. */
// Only whole lines with a real number: 0 would mean this whole group of processes, and half a number someone else's.
const readPids = (file) => (existsSync(file) ? [...readFileSync(file, 'utf8').matchAll(/^([1-9]\d*)\n/gm)].map((match) => Number(match[1])) : []);

// Every program that a test here leaves running on purpose ends by itself after a while, so that none stays when the
// test, or the run of all tests, is stopped before it can end the program.
function makeRepo(t) {
  const folder = realpathSync(mkdtempSync(join(tmpdir(), 'second-brain-fix-proof-test-')));
  t.after(() => rmSync(folder, { recursive: true, force: true, maxRetries: 5 }));
  const [root, temp] = [join(folder, 'repo'), join(folder, 'temp')];
  mkdirSync(root);
  mkdirSync(temp);
  const env = {
    ...Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('GIT_') && name !== 'NODE_TEST_CONTEXT')),
    TMPDIR: temp, TEMP: temp, TMP: temp, CARGO_TARGET_DIR: join(folder, 'target'),
    GIT_CONFIG_GLOBAL: join(folder, 'none'), GIT_CONFIG_NOSYSTEM: '1',
    GIT_AUTHOR_NAME: 't', GIT_AUTHOR_EMAIL: 't@example.com', GIT_COMMITTER_NAME: 't', GIT_COMMITTER_EMAIL: 't@example.com',
  };
  const git = (...args) => {
    const { status, stdout, stderr } = spawnSync('git', args, { cwd: root, encoding: 'utf8', env });
    assert.equal(status, 0, stderr);
    return stdout.trim();
  };
  const commit = (message, files = {}) => {
    for (const [path, text] of Object.entries(files)) {
      mkdirSync(dirname(join(root, path)), { recursive: true });
      writeFileSync(join(root, path), text);
    }
    git('add', '-A');
    git('commit', '-q', '--allow-empty', '-m', message);
    return git('rev-parse', 'HEAD');
  };
  const prove = (...args) => {
    const { status, stdout, stderr } = spawnSync(process.execPath, [script, '--json', ...args], { cwd: root, encoding: 'utf8', env });
    // Every run, whatever it found, leaves its temporary folder empty.
    assert.deepEqual(readdirSync(temp), []);
    if (!stdout) return { status, stderr };
    const report = JSON.parse(stdout);
    return { status, report, verdicts: Array.isArray(report) ? undefined : report.commits.map(({ verdict, kind }) => kind ?? verdict) };
  };
  git('init', '-q');
  commit('feat: start', { 'package.json': '{"type":"module"}', '.gitignore': 'node_modules\n', 'src/add.mjs': WRONG, 'tests/old.test.mjs': testOf('add(0, 0)', 0) });
  git('update-ref', 'refs/remotes/origin/main', 'HEAD');
  return { root, temp, env, git, commit, prove };
}
const WRONG = 'export const add = (a, b) => a - b;\n';
const RIGHT = 'export const add = (a, b) => a + b;\n';
const testOf = (call, result, options = '{}') => `import assert from 'node:assert/strict';
import test from 'node:test';
import { add } from '../src/add.mjs';
test('it adds', ${options}, () => assert.equal(${call}, ${result}));
`;
const PROVEN = { 'src/add.mjs': RIGHT, 'tests/add.test.mjs': testOf('add(1, 2)', 3) };

test('a fix whose test fails without it is proven, and a second run runs nothing', (t) => {
  const { root, git, commit, prove } = makeRepo(t);
  commit('fix(math)!: add', { ...PROVEN, 'src/new.mjs': 'export {};\n', 'docs/a.md': 'x' });
  commit('feat: more', { 'src/other.mjs': '' });
  commit('fix: a typo in the documents', { 'README.md': 'x' });
  // Work that is not committed: an edit, a staged file and a stash.
  writeFileSync(join(root, 'src/add.mjs'), 'stashed');
  git('stash');
  writeFileSync(join(root, 'src/add.mjs'), 'edited');
  writeFileSync(join(root, 'staged.txt'), 'x');
  git('add', 'staged.txt');
  const mine = () => [git('status', '--porcelain'), git('stash', 'list'), git('worktree', 'list'), readFileSync(join(root, 'src/add.mjs'), 'utf8')];
  const before = mine();

  const first = prove();
  assert.equal(first.status, 0);
  assert.deepEqual(first.verdicts, ['proven', 'nothing']);
  assert.equal(first.report.commits[0].test, 'it adds');
  assert.match(first.report.commits[0].message, /strictly equal/);
  assert.equal(first.report.commits[0].cached, undefined);
  assert.equal(prove().report.commits[0].cached, true);
  assert.deepEqual(mine(), before);
});

test('a test that passes without the fix, a skipped one and none at all prove nothing', (t) => {
  const { commit, prove } = makeRepo(t);
  commit('fix: weak', { 'src/add.mjs': RIGHT, 'tests/add.test.mjs': testOf('add(3, 0)', 3) });
  commit('fix: skipped', { 'src/add.mjs': WRONG, 'tests/add.test.mjs': testOf('add(3, 1)', 2, '{ skip: true }') });
  commit('fix: none', { 'src/add.mjs': RIGHT });
  commit('fix: red with the fix', { 'src/add.mjs': WRONG, 'tests/add.test.mjs': testOf('add(3, 1)', 4) });
  const { status, verdicts } = prove();
  assert.equal(status, 1);
  assert.deepEqual(verdicts, ['passes', 'skipped', 'none', 'broken']);
});

test('a merge that is a fix is checked against the branch it was made on, and may settle an older fix', (t) => {
  const { git, commit, prove } = makeRepo(t);
  const main = git('branch', '--show-current');
  const fix = commit('fix: none', { 'src/other.mjs': '' });
  const merge = (message, files) => {
    git('checkout', '-q', '-b', 'side', 'HEAD^');
    commit('feat: more', { [`src/${message.length}.mjs`]: '' });
    git('checkout', '-q', main);
    git('merge', '-q', '--no-ff', '--no-commit', 'side');
    git('branch', '-q', '-D', 'side');
    commit(message, files);
  };
  merge('fix: resolve it wrong', { 'src/add.mjs': RIGHT });
  merge('fix: resolve it', { 'src/add.mjs': WRONG, 'tests/add.test.mjs': testOf('add(3, 1)', 2) });
  merge(`Merge the rest\n\nFix-Proof-For: ${fix} none, seen by hand`, {});
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['excused', 'none', 'proven'], JSON.stringify(report, null, 1));
});

test('a test that fails with the fix too does not count because its namesake passes', (t) => {
  const { commit, prove } = makeRepo(t);
  const twins = (groups) => testOf('add(3, 0)', 3).replace(/test\('it adds'.*/s, `const check = (sum) => test('it adds', () => assert.equal(sum, 3));\n${groups}\n`)
    .replace("import test from 'node:test';", "import test, { describe } from 'node:test';");
  commit('fix: in two groups', { 'src/add.mjs': RIGHT, 'tests/add.test.mjs': twins("describe('a', () => check(add(3, 0)));\ndescribe('b', () => check(add(3, 1)));") });
  commit('fix: in one place', { 'src/add.mjs': WRONG, 'tests/add.test.mjs': twins('for (const b of [0, 9]) check(add(3, b));') });
  const { verdicts } = prove();
  assert.deepEqual(verdicts, ['passes', 'broken']);
});

test('a missing export, a test of a new file only and an error that is no assertion prove nothing', (t) => {
  const { commit, prove } = makeRepo(t);
  commit('fix: new export', { 'src/add.mjs': `${RIGHT}export const sum = add;\n`, 'tests/add.test.mjs': testOf('sum(1, 2)', 3).replace('{ add }', '{ sum }') });
  commit('fix: new file', { 'src/add.mjs': `${WRONG}export const sum = add;\n`, 'src/two.mjs': RIGHT, 'tests/two.test.mjs': testOf('add(1, 2)', 3).replace('add.mjs', 'two.mjs') });
  commit('fix: accident', { 'src/two.mjs': 'export const add = (a, b) => (a ?? 0) + b.length;\n', 'tests/two.test.mjs': testOf("add(null, 'ab')", 2).replace('add.mjs', 'two.mjs') });
  commit('fix: throws', { 'src/two.mjs': 'export const add = (a, b) => b?.length;\n', 'tests/two.test.mjs': testOf('add(1)', 'undefined').replace('add.mjs', 'two.mjs') });
  const { status, report, verdicts } = prove();
  assert.equal(status, 1);
  assert.deepEqual(verdicts, ['import', 'new-only', 'proven', 'error']);
  assert.match(report.commits[0].reason, /does not provide an export named 'sum'/);
  assert.match(report.commits[0].advice, /`refactor`/);
});

test('tests of what the fix added do not hide the test beside them, nor count as proof', (t) => {
  const { commit, prove } = makeRepo(t);
  const beside = (call, imports) => testOf(call, 3).replace("import { add } from '../src/add.mjs';", imports).replace('it adds', 'the sum');
  const both = "import {\n  add,\n  sum,\n} from '../src/add.mjs';\nimport { two } from '../src/two.mjs';";
  const added = "test('sum', () => assert.throws(() => sum(two), /no second/));\n";
  commit('fix: beside', { 'src/add.mjs': `${RIGHT}export const sum = () => { throw new Error('no second'); };\n`, 'src/two.mjs': 'export const two = 2;\n', 'tests/add.test.mjs': beside('add(1, 2)', both) + added });
  commit('fix: only an export', { 'src/two.mjs': 'export const two = 2;\nexport const four = () => { throw new Error("no second"); };\n', 'tests/four.test.mjs': beside('add(3, 0)', "import { add } from '../src/add.mjs';\nimport { four } from '../src/two.mjs';") + added.replace('sum(two)', 'four()') });
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['proven', 'import'], JSON.stringify(report.commits, null, 1));
  assert.equal(report.commits[0].test, 'the sum');
});

test('a new file that is only missing is no defect, in a Node test or a Rust one', (t) => {
  const { commit, prove } = makeRepo(t);
  const runs = (name) => `import assert from 'node:assert/strict';\nimport { spawnSync } from 'node:child_process';\nimport test from 'node:test';\ntest('it runs', () => assert.equal(spawnSync(process.execPath, ['${name}']).status, 0));\n`;
  commit('fix: a script', { 'scripts/new.mjs': '', 'tests/new.test.mjs': runs('scripts/new.mjs') });
  commit('fix: a script and what it runs', { 'scripts/two.mjs': "import '../src/two.mjs';\n", 'src/add.mjs': RIGHT, 'tests/new.test.mjs': runs('scripts/two.mjs'), 'src/two.mjs': "import { add } from './add.mjs';\nif (add(1, 2) !== 3) process.exit(1);\n" });
  const reads = 'assert_eq!(std::fs::read_to_string("rules.txt").unwrap(), "one");';
  commit('feat: crate', { 'src-tauri/Cargo.toml': CARGO, 'src-tauri/Cargo.lock': LOCK, ...crate('pub fn one() -> i32 {\n    2\n}\n', '') });
  commit('fix: a data file', { 'src-tauri/rules.txt': 'one', ...crate('pub fn one() -> i32 {\n    1 + 1\n}\n', rustTest('reads', reads)) });
  // The new item leans on a signature that goes back, so in the last try only the file stays.
  commit('fix: a data file and an item', { 'src-tauri/more.txt': 'one', ...crate('pub fn one(a: i32) -> i32 {\n    a\n}\npub static SAME: fn(i32) -> i32 = one;\n', rustTest('reads', reads.replace('rules', 'more'))) });
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['new-only', 'proven', 'new-only', 'compile'], JSON.stringify(report.commits, null, 1));
});

test('a function that the fix added is still missing inside assert.throws', (t) => {
  const { commit, prove } = makeRepo(t);
  const throwing = (name) => `export const ${name} = () => { throw Object.assign(new Error('denied'), { code: 'BAD' }); };\n`;
  const throws = (imports, call, expected) => `import assert from 'node:assert/strict';\nimport test from 'node:test';\n${imports} from '../src/add.mjs';\ntest('it throws', () => ${call}, ${expected}));\n`;
  commit('fix: whole module', { 'src/add.mjs': WRONG + throwing('one'), 'tests/one.test.mjs': throws('import * as lib', 'assert.throws(() => lib.one()', '/denied/') });
  commit('fix: by name', { 'src/add.mjs': WRONG + throwing('two'), 'tests/one.test.mjs': '', 'tests/two.test.mjs': throws('import { two }', 'assert.throws(() => two()', "{ code: 'BAD' }") });
  commit('fix: a promise', { 'src/add.mjs': WRONG + throwing('three'), 'tests/two.test.mjs': throws('import * as lib', 'assert.rejects(async () => lib.three()', "{ code: 'BAD' }") });
  // What was there before and did not throw is a defect.
  commit('fix: throws at last', { 'src/add.mjs': 'export const add = () => { throw new Error("denied"); };\n', 'tests/two.test.mjs': throws('import * as lib', 'assert.throws(() => lib.add()', '/denied/') });
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['error', 'import', 'error', 'proven'], JSON.stringify(report.commits, null, 1));
});

test('a changed sample counts for the tests that read it', (t) => {
  const { commit, prove } = makeRepo(t);
  commit('test: samples', { 'tests/samples.test.mjs': "import assert from 'node:assert/strict';\nimport { readFileSync } from 'node:fs';\nimport test from 'node:test';\nimport { add } from '../src/add.mjs';\nconst [a, b, sum] = JSON.parse(readFileSync(new URL('./fixtures/sum.json', import.meta.url)));\ntest('the sample', () => assert.equal(add(a, b), sum));\n", 'tests/fixtures/sum.json': '[1,0,1]' });
  commit('fix: add', { 'src/add.mjs': RIGHT, 'tests/fixtures/sum.json': '[1,2,3]' });
  assert.deepEqual(prove().verdicts, ['proven']);
});

test('the list of known mistakes is no document', (t) => {
  const { commit, prove } = makeRepo(t);
  const list = 'docs/agents/defects/forms.json';
  commit('docs: list', { [list]: '[]' });
  commit('fix: list', { [list]: '["one"]', 'tests/list.test.mjs': `import assert from 'node:assert/strict';\nimport { readFileSync } from 'node:fs';\nimport test from 'node:test';\ntest('one form', () => assert.equal(JSON.parse(readFileSync('${list}', 'utf8')).length, 1));\n` });
  commit('fix: weak', { [list]: '["two"]' });
  assert.deepEqual(prove().verdicts, ['proven', 'none']);
});

test('a fix that changes the installed packages is unchecked, unless its other changes prove it', (t) => {
  const { root, commit, prove } = makeRepo(t);
  // What is installed here is the package after the fix.
  mkdirSync(join(root, 'node_modules/dep'), { recursive: true });
  writeFileSync(join(root, 'node_modules/dep/package.json'), '{"name":"dep","main":"index.js"}');
  writeFileSync(join(root, 'node_modules/dep/index.js'), 'exports.value = 2;\n');
  const wants = (version, more = {}) => ({ 'package.json': JSON.stringify({ type: 'module', dependencies: { dep: version }, ...more }) });
  const uses = "import assert from 'node:assert/strict';\nimport test from 'node:test';\nimport dep from 'dep';\ntest('two', () => assert.equal(dep.value, 2));\n";
  commit('feat: dep', wants('1.0.0'));
  commit('fix: update dep', { ...wants('2.0.0'), 'tests/dep.test.mjs': uses });
  commit('fix: update and add', { ...wants('3.0.0'), 'pnpm-lock.yaml': 'x', ...PROVEN });
  commit('fix: a script', { ...wants('3.0.0', { scripts: { a: 'b' } }), 'tests/dep.test.mjs': `${uses}// More.\n` });
  const { status, report, verdicts } = prove();
  assert.deepEqual(verdicts, ['unchecked', 'proven', 'passes'], JSON.stringify(report.commits, null, 1));
  assert.equal(status, 1);
  assert.match(report.commits[0].reason, /^it changes package\.json, and .*`Fix-Proof: none, <reason>`/);
});

test('a changed crate version counts with and without the fix', (t) => {
  const { commit, prove } = makeRepo(t);
  const [one, two] = ['1', '2'].map((version) => ({
    'src-tauri/Cargo.toml': `${CARGO}\n[dependencies]\nsum = { path = "sum-${version}" }\n`,
    'src-tauri/Cargo.lock': `version = 4\n\n[[package]]\nname = "sample"\nversion = "0.1.0"\ndependencies = [\n "sum",\n]\n\n[[package]]\nname = "sum"\nversion = "${version}.0.0"\n`,
  }));
  const sum = (version, body) => ({ [`src-tauri/sum-${version}/Cargo.toml`]: `[package]\nname = "sum"\nversion = "${version}.0.0"\nedition = "2021"\n`, [`src-tauri/sum-${version}/src/lib.rs`]: `pub fn add(a: i32, b: i32) -> i32 {\n    ${body}\n}\n` });
  commit('feat: crate', { ...one, ...sum(1, 'a - b'), ...sum(2, 'a + b'), ...crate('pub use sum::add;\n', '') });
  commit('fix: update sum', { ...two, ...crate('pub use sum::add;\n', rustTest('adds', 'assert_eq!(add(1, 2), 3);')) });
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['proven'], JSON.stringify(report.commits, null, 1));
});

test('a trailer with a reason excuses a fix, on the commit or on a later one, and is listed', (t) => {
  const { commit, prove } = makeRepo(t);
  const own = commit('fix: one\n\nWhy.\n\nFix-Proof: none, needs a Windows desktop\nCo-Authored-By: A <a@example.com>', { 'src/add.mjs': RIGHT });
  const late = commit('fix: two', { 'src/add.mjs': WRONG });
  commit(`docs: say why\n\nFix-Proof-For: ${late.slice(0, 9)} none, a race nobody can time`);
  assert.deepEqual([prove().status, prove().verdicts], [0, ['excused', 'excused']]);
  assert.deepEqual(prove('--exceptions').report.map(({ sha, reason }) => [sha, reason]), [[own, 'needs a Windows desktop'], [late, 'a race nobody can time']]);
});

test('trailers still hold on commits that were cherry-picked', (t) => {
  const { git, commit, prove } = makeRepo(t);
  git('checkout', '-qb', 'theirs');
  const one = commit('fix: one', { 'src/add.mjs': RIGHT });
  const two = commit('fix: two\n\nFix-Proof: none, a race nobody can time', { 'src/two.mjs': RIGHT });
  const tests = commit(`test: one\n\nFix-Proof-For: ${one.slice(0, 9)}`, { 'tests/add.test.mjs': testOf('add(1, 2)', 3) });
  git('checkout', '-q', '-');
  commit('feat: ours', { 'src/three.mjs': '' });
  git('cherry-pick', '-x', one, two, tests);
  assert.deepEqual([prove().status, prove().verdicts, prove().report.notes], [0, ['proven', 'excused'], []]);
});

test('a trailer without a reason, outside the last paragraph or for a wrong commit counts for nothing', (t) => {
  const { git, commit, prove } = makeRepo(t);
  const start = git('rev-parse', 'HEAD');
  commit('fix: one\n\nFix-Proof: none', { 'src/add.mjs': RIGHT });
  const two = commit('fix: two\n\nFix-Proof: none, a reason\n\nCo-Authored-By: A <a@example.com>', { 'src/add.mjs': WRONG });
  commit(`docs: wrong\n\nFix-Proof-For: ${start} none, not on this branch\nFix-Proof-For: abc none, too short\nFix-Proof-For: ${two} none`);
  // It names a later commit's tests, and that commit adds a test which passes without the fix too.
  const weak = commit(`test: weak\n\nFix-Proof-For: ${two}`, { 'tests/add.test.mjs': testOf('add(3, 0)', 3) });
  const { status, report, verdicts } = prove();
  assert.equal(status, 1);
  assert.deepEqual(verdicts, ['none', 'passes']);
  assert.equal(report.notes.length, 5);
  assert.match(report.commits[1].reason, new RegExp(`^tests of ${weak.slice(0, 9)}: .*; it changes no test$`));
});

test('a reason on more than one line is whole when it is indented, and reported when it is not', (t) => {
  const { commit, prove } = makeRepo(t);
  commit('fix: one\n\nFix-Proof: none, a race that\n  nobody can time\nCo-Authored-By: A <a@example.com>', { 'src/add.mjs': RIGHT });
  assert.deepEqual([prove().report.exceptions[0].reason, prove().report.notes], ['a race that nobody can time', []]);
  commit('fix: two\n\nFix-Proof: none, a race that\nnobody can time\nCo-Authored-By: A <a@example.com>', { 'src/add.mjs': WRONG });
  commit('fix: three\n\nFix-Proof: none, a race that\nnobody can time', { 'src/add.mjs': RIGHT });
  const { exceptions, notes } = prove().report;
  assert.equal(notes.length, 2, JSON.stringify({ exceptions, notes }));
  for (const text of notes) assert.match(text, /indent/);
});

test('the tests of a later commit prove an older fix, though the file has changed since', (t) => {
  const { commit, prove } = makeRepo(t);
  const pad = '// one\n// two\n// three\n// four\n';
  commit('feat: room', { 'src/add.mjs': WRONG + pad });
  const fix = commit('fix: add', { 'src/add.mjs': RIGHT + pad });
  commit('feat: names', { 'src/add.mjs': `${RIGHT}${pad}export const name = 'add';\n` });
  const later = commit(`test: add\n\nFix-Proof-For: ${fix}`, { 'tests/add.test.mjs': testOf('add(1, 2)', 3) });
  const { status, report } = prove();
  assert.equal(status, 0);
  assert.equal(report.commits[0].by, later);
  assert.equal(prove().report.commits[0].cached, true);

  // Once a later commit rewrote the line itself, the fix cannot be taken out.
  const second = commit('fix: strings', { 'src/add.mjs': RIGHT.replace('a + b', 'Number(a) + b') + pad });
  commit(`test: strings\n\nFix-Proof-For: ${second}`, { 'src/add.mjs': RIGHT.replace('a + b', 'Number(a) + Number(b)') + pad, 'tests/add.test.mjs': testOf("add('1', 2)", 3) });
  const blocked = prove();
  assert.equal(blocked.status, 1);
  assert.equal(blocked.verdicts[1], 'covered');
});

test('what a later commit did to a file of an older fix is not taken out with the fix', (t) => {
  const { git, commit, prove } = makeRepo(t);
  const later = (name, fix, files) => commit(`test: ${name}\n\nFix-Proof-For: ${fix}`, files);
  // The mode goes through the index, so that it is the same on every system.
  const withMode = (mode, message, files) => {
    commit('chore: files', files);
    git('update-index', `--chmod=${mode}`, 'src/run.sh');
    git('commit', '-q', '--amend', '--allow-empty', '-m', message);
    git('checkout', '-q', '--', 'src/run.sh');
    return git('rev-parse', 'HEAD');
  };
  const modeTest = (mode) => `import assert from 'node:assert/strict';\nimport { statSync } from 'node:fs';\nimport { test } from 'node:test';\ntest('mode', { skip: process.platform === 'win32' }, () => assert.equal(statSync('src/run.sh').mode & 0o777, ${mode}));\n`;

  commit('feat: value', { 'src/value.mjs': 'export const value = 1;\n', 'src/run.sh': 'echo 1\n' });
  git('rm', '-q', 'src/value.mjs');
  const removed = commit('fix: remove');
  later('again', removed, { 'src/value.mjs': 'export const value = 3;\n', 'tests/value.test.mjs': "import assert from 'node:assert/strict';\nimport { test } from 'node:test';\nimport { value } from '../src/value.mjs';\ntest('value', () => assert.equal(value, 3));\n" });

  const content = commit('fix: content', { 'src/run.sh': 'echo 2\n' });
  withMode('+x', `test: mode\n\nFix-Proof-For: ${content}`, { 'tests/mode.test.mjs': modeTest('0o755') });

  const plain = withMode('-x', 'fix: mode', {});
  withMode('+x', `test: mode again\n\nFix-Proof-For: ${plain}`, { 'tests/mode.test.mjs': modeTest('0o755 ') });
  const own = withMode('-x', 'fix: own mode', { 'tests/mode.test.mjs': modeTest('0o644') });

  const { report, verdicts } = prove();
  const windows = process.platform === 'win32';
  assert.deepEqual(verdicts, ['covered', windows ? 'skipped' : 'passes', windows ? 'skipped' : 'covered', windows ? 'skipped' : 'proven'], JSON.stringify(report.commits, null, 1));
  assert.match(report.commits[0].reason, /a later commit added src\/value\.mjs again/);
  assert.equal(report.commits[3].sha, own);
});

test('it stops with 2 when it cannot check', (t) => {
  const { git, commit, prove } = makeRepo(t);
  commit('fix: add', PROVEN);
  assert.equal(prove('--base', 'nowhere').status, 2);
  assert.equal(prove('--unknown').status, 2);
  git('update-ref', '-d', 'refs/remotes/origin/main');
  assert.match(prove().stderr, /could not check/);
});

test('an interrupted run stops its tests and removes its folder, and the next run ends those of a killed one', { skip: process.platform !== 'linux' && 'only Linux tells whose a process is, and on Windows a signal ends the process without notice' }, async (t) => {
  const { root, temp, env, commit, prove } = makeRepo(t);
  const started = join(root, 'node_modules/started');
  mkdirSync(dirname(started));
  commit('fix: add', { ...PROVEN, 'tests/add.test.mjs': `${testOf('add(1, 2)', 3)}import { writeFileSync } from 'node:fs';
if (process.env.HANG) test('hangs', () => { writeFileSync('node_modules/started', process.pid + '\\n'); return new Promise((resolve) => setTimeout(resolve, 120_000)); });
` });
  const interrupt = async (signal) => {
    rmSync(started, { force: true });
    const child = spawn(process.execPath, [script], { cwd: root, env: { ...env, HANG: '1' }, stdio: 'ignore' });
    const ended = new Promise((resolve) => child.on('close', resolve));
    const deadline = Date.now() + 30_000;
    while (!readPids(started).length && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
    const [pid] = readPids(started);
    child.kill(signal);
    const code = await ended;
    assert.ok(pid, 'its test never started');
    return { code, pid };
  };
  const { code, pid } = await interrupt('SIGINT');
  assert.equal(code, 2);
  assert.deepEqual(readdirSync(temp), []);
  assert.throws(() => process.kill(pid, 0), { code: 'ESRCH' });

  const killed = await interrupt('SIGKILL');
  t.after(() => { try { process.kill(killed.pid, 'SIGKILL'); } catch { /* as it should be */ } });
  assert.equal(readdirSync(temp).length, 1);
  assert.equal(process.kill(killed.pid, 0), true, 'its tests go on without it');
  assert.equal(prove().status, 0);
  assert.throws(() => process.kill(killed.pid, 0), { code: 'ESRCH' }, 'the next run left them running');
  // The packages a checkout links to are not part of it.
  assert.ok(existsSync(started));
});

test('no run of the tests sees what an earlier one left, in the checkout or in the home', (t) => {
  const { commit, prove } = makeRepo(t);
  // It finds nothing there the first time, and its own file the second time.
  const first = `import { existsSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
for (const folder of ['.', homedir()]) test('first in ' + folder.length, () => {
  const file = join(folder, 'settings');
  assert.equal(existsSync(file), false);
  writeFileSync(file, '');
});
`;
  commit('fix: weak', { 'src/add.mjs': RIGHT, 'tests/add.test.mjs': testOf('add(3, 0)', 3) + first });
  // One file that needs what the fix added makes the others run again.
  commit('fix: export', { 'src/add.mjs': `${RIGHT}export const sum = add;\n`, 'tests/add.test.mjs': testOf('add(4, 0)', 4) + first, 'tests/sum.test.mjs': testOf('sum(1, 2)', 3).replace('{ add }', '{ sum }') });
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['passes', 'import'], JSON.stringify(report.commits, null, 1));
});

test('two runs that see the same dead run do not take its folder from each other', (t) => {
  const { root, temp, env } = makeRepo(t);
  // `rival` claims the folder at the moment the other run learns that the owner is gone.
  const claim = (...rival) => {
    const code = `import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import { syncBuiltinESMExports } from 'node:module';
const rename = fs.renameSync;
const moved = [];
fs.renameSync = (from, to) => { rename(from, to); moved.push(from); };
syncBuiltinESMExports();
const { Checkout } = await import(${JSON.stringify(new URL('../scripts/fix-proof/checkout.mjs', import.meta.url).href)});
const kill = process.kill.bind(process);
let rival = ${JSON.stringify(rival)};
let held;
process.kill = (pid, signal) => {
  try {
    return kill(pid, signal);
  } catch (error) {
    const [code] = rival;
    rival = [];
    if (code) held = spawnSync(process.execPath, ['--input-type=module', '-e', code], { encoding: 'utf8' }).stdout;
    throw error;
  }
};
const { folder } = new Checkout(process.cwd(), 'race');
fs.writeFileSync(folder + '/mine', '');
console.log(JSON.stringify({ folder, moved, rival: held && JSON.parse(held).folder }));
`;
    return { code, run: () => {
      const { stdout, stderr } = spawnSync(process.execPath, ['--input-type=module', '-e', code], { cwd: root, encoding: 'utf8', env });
      assert.ok(stdout, stderr);
      return JSON.parse(stdout);
    } };
  };
  // Each of these ends without removing its folder, as a killed run does.
  const { folder: dead } = claim().run();
  const { folder, moved, rival } = claim(claim().code).run();
  assert.equal(rival, dead);
  assert.notEqual(folder, rival);
  // Not for a moment either: the rival is at work in there.
  assert.ok(!moved.includes(rival), 'it moved the folder of the rival');
  assert.equal(readdirSync(temp).length, 2);
});

test('a process that a test left running ends with the run, also one that left its group', { skip: process.platform !== 'linux' && 'nothing links it to the run there' }, async (t) => {
  const { root, commit, prove } = makeRepo(t);
  mkdirSync(join(root, 'node_modules'));
  commit('fix: add', { ...PROVEN, 'tests/add.test.mjs': `${testOf('add(1, 2)', 3)}import { spawn } from 'node:child_process';
import { appendFileSync } from 'node:fs';
for (const detached of [false, true]) {
  const child = spawn(process.execPath, ['-e', 'setTimeout(() => {}, 120_000)'], { stdio: 'ignore', detached });
  child.unref();
  appendFileSync('node_modules/pids', child.pid + '\\n');
}
` });
  assert.deepEqual(prove().verdicts, ['proven']);
  const pids = readPids(join(root, 'node_modules/pids'));
  assert.equal(pids.length, 4);
  const alive = () => pids.filter((pid) => {
    try {
      return process.kill(pid, 0);
    } catch {
      return false;
    }
  });
  t.after(() => alive().forEach((pid) => process.kill(pid, 'SIGKILL')));
  const deadline = Date.now() + 5_000;
  while (alive().length && Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
  assert.deepEqual(alive(), []);
});

test('a program that holds the output and cannot be found does not hold up the limit', async (t) => {
  const folder = mkdtempSync(join(tmpdir(), 'second-brain-fix-proof-test-'));
  const pidFile = join(folder, 'pid');
  const holds = () => {
    const [pid] = readPids(pidFile);
    try {
      return pid !== undefined && process.kill(pid, 0);
    } catch {
      return false;
    }
  };
  t.after(async () => {
    if (holds()) process.kill(readPids(pidFile)[0], 'SIGKILL');
    const deadline = Date.now() + 5_000;
    while (holds() && Date.now() < deadline) {
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
    rmSync(folder, { recursive: true, maxRetries: 5 });
  });
  const holder = "setTimeout(() => {}, 20_000)";
  const main = `const child = require('node:child_process').spawn(process.execPath, ['-e', ${JSON.stringify(holder)}], { stdio: 'inherit', detached: true, env: {} });
child.unref();
require('node:fs').writeFileSync(${JSON.stringify(pidFile)}, child.pid + '\\n');`;
  const code = `(await import('node:fs')).writeFileSync(${JSON.stringify(join(folder, 'owner-'))} + process.pid + '-test', '');
const { run } = await import(${JSON.stringify(new URL('../scripts/fix-proof/checkout.mjs', import.meta.url).href)});
const started = Date.now();
const { timeout } = await run(process.execPath, ['-e', ${JSON.stringify(main)}], { cwd: '.', env: { ...process.env, HOME: ${JSON.stringify(join(folder, 'home'))} }, limit: 1_000 });
console.log(JSON.stringify({ timeout, late: Date.now() - started > 10_000 }));
process.exit();
`;
  const { stdout, stderr } = spawnSync(process.execPath, ['--input-type=module', '-e', code], { encoding: 'utf8' });
  assert.equal(stdout, '{"timeout":true,"late":false}\n', stderr);
  assert.ok(holds(), 'the program was still there, so the limit did not wait for it');
});

for (const [whose, prefix] of [['that is not of this tool', 'users-'], ['of another run', 'second-brain-fix-proof-test-']]) test(`a program never runs with a home ${whose}, because all beside that home is killed`, (t) => {
  const folder = mkdtempSync(join(tmpdir(), prefix));
  writeFileSync(join(folder, `owner-${process.pid}-test`), '');
  t.after(() => rmSync(folder, { recursive: true }));
  const others = spawn(process.execPath, ['-e', 'setTimeout(() => {}, 20_000)'], { env: { HOME: join(folder, 'someone') }, stdio: 'ignore' });
  t.after(() => others.kill('SIGKILL'));
  const code = `const { run } = await import(${JSON.stringify(new URL('../scripts/fix-proof/checkout.mjs', import.meta.url).href)});
const outcome = await run(process.execPath, ['-e', ''], { cwd: '.', env: { ...process.env, HOME: ${JSON.stringify(join(folder, 'me'))} }, limit: 5_000 }).then(() => 'ran', ({ message }) => message);
let alive = true;
try { process.kill(${others.pid}, 0); } catch { alive = false; }
const ended = alive && process.platform === 'linux' && /^State:\\s+Z/m.test((await import('node:fs')).readFileSync('/proc/${others.pid}/status', 'utf8'));
console.log(JSON.stringify({ outcome, alive: alive && !ended }));
`;
  const { stdout, stderr } = spawnSync(process.execPath, ['--input-type=module', '-e', code], { encoding: 'utf8' });
  assert.deepEqual(JSON.parse(stdout), { outcome: `${join(folder, 'me')} is no home of a checkout of this run`, alive: true }, stderr);
});

test('on Windows a program that still uses the checkout stops the run, and the next run takes another', { skip: process.platform !== 'win32' && 'the system it is about' }, (t) => {
  const { root, env, commit } = makeRepo(t);
  const [packages, file] = [join(root, 'node_modules'), join(root, 'node_modules/pid')];
  mkdirSync(packages);
  commit('fix: add', { ...PROVEN, 'tests/add.test.mjs': `${testOf('add(1, 2)', 3)}import { spawn } from 'node:child_process';
import { existsSync, writeFileSync } from 'node:fs';
if (!existsSync('node_modules/pid')) {
  const child = spawn(process.execPath, ['-e', 'setTimeout(() => {}, 120_000)'], { stdio: 'ignore', detached: true });
  child.unref();
  writeFileSync('node_modules/pid', child.pid + '\\n');
}
` });
  const start = () => spawnSync(process.execPath, [script], { cwd: root, encoding: 'utf8', env });
  const [held, next] = [start(), start()];
  const [pid] = readPids(file);
  assert.ok(pid, held.stdout + held.stderr);
  process.kill(pid);
  assert.equal(held.status, 2, held.stdout + held.stderr);
  assert.match(held.stderr, /a program that a test started still uses .*, so end that program first/);
  assert.equal(next.status, 0, next.stdout + next.stderr);
});

test('tests get a home of their own, which goes with the checkout, and the build tools stay', (t) => {
  const { root, temp, commit, prove } = makeRepo(t);
  mkdirSync(join(root, 'node_modules'));
  commit('fix: add', { ...PROVEN, 'tests/add.test.mjs': `${testOf('add(1, 2)', 3)}import { appendFileSync, chmodSync, mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { homedir, tmpdir } from 'node:os';
import { join } from 'node:path';
appendFileSync('node_modules/seen', JSON.stringify({ env: process.env, folders: [homedir(), tmpdir()] }) + '\\n');
writeFileSync(join(process.env.LOCALAPPDATA, 'note'), '');
writeFileSync(join(process.env.XDG_CONFIG_HOME, 'note'), '');
const locked = mkdtempSync(join(tmpdir(), 'locked-'));
mkdirSync(join(locked, 'inside'));
chmodSync(locked, 0o000);
` });
  assert.deepEqual(prove().verdicts, ['proven']);
  const seen = readFileSync(join(root, 'node_modules/seen'), 'utf8').trim().split('\n').map((line) => JSON.parse(line));
  assert.equal(seen.length, 2);
  // Whatever goes on after its test cannot write into the home of the next one.
  assert.notEqual(seen[0].folders[0], seen[1].folders[0]);
  for (const { env, folders } of seen) {
    const moved = ['HOME', 'USERPROFILE', 'APPDATA', 'LOCALAPPDATA', 'TEMP', 'TMP', 'TMPDIR', 'XDG_CACHE_HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_RUNTIME_DIR', 'XDG_STATE_HOME'];
    for (const folder of [...folders, ...moved.map((name) => env[name])]) assert.ok(folder?.startsWith(join(temp, 'second-brain-fix-proof-')), folder);
    assert.match(env.DBUS_SESSION_BUS_ADDRESS, /second-brain-fix-proof-.*none$/);
    assert.equal(env.CARGO_HOME, process.env.CARGO_HOME ?? join(homedir(), '.cargo'));
    assert.equal(env.RUSTUP_HOME, process.env.RUSTUP_HOME ?? join(homedir(), '.rustup'));
  }
});

const CARGO = '[package]\nname = "sample"\nversion = "0.1.0"\nedition = "2021"\n';
const LOCK = 'version = 4\n\n[[package]]\nname = "sample"\nversion = "0.1.0"\n';
const crate = (shipped, tests) => ({ 'src-tauri/src/lib.rs': `${shipped}\n#[cfg(test)]\nmod tests {\n    use super::*;\n${tests}}\n` });
const rustTest = (name, body) => `    #[test]\n    fn ${name}() {\n        ${body}\n    }\n`;

test('a Rust fix is taken out from under the tests in its own file', (t) => {
  const { commit, prove } = makeRepo(t);
  const zero = rustTest('zero', 'assert_eq!(add(0, 0), 0);');
  const three = rustTest('three', 'assert_eq!(add(1, 2), 3);');
  commit('feat: crate', {
    'src-tauri/Cargo.toml': CARGO,
    'src-tauri/Cargo.lock': LOCK,
    ...crate('pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n', zero),
  });
  const added = 'pub fn add(a: i32, b: i32) -> i32 {\n    #[cfg(test)]\n    HOOK.with(|hook| hook.set(true));\n    a + b\n}\n\n#[cfg(test)]\nthread_local! {\n    static HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };\n}\n';
  commit('fix: add', crate(added, zero + three));
  commit('fix: weak', crate(added.replace('a + b', 'b + a'), zero + three + rustTest('five', 'assert_eq!(add(2, 3), 5);')));
  commit('fix: helper', crate(`${added}pub fn sum(a: i32, b: i32) -> i32 {\n    add(a, b)\n}\n`, zero + three + rustTest('six', 'assert_eq!(sum(3, 3), 6);')));
  commit('fix: ignored', crate(added, zero + three + rustTest('seven', 'assert_eq!(add(3, 4), 7);').replace('#[test]', '#[test]\n    #[ignore]')));
  // The test of a new helper does not build without the fix, and does not hide the test beside it.
  const beside = `    use super::twice as double;\n${rustTest('eight', 'assert_eq!(add(4, 4), double(0));')}${rustTest('nine', 'assert_eq!(add(1, 1), 0);')}`;
  commit('fix: beside', crate(`${added.replace('a + b', 'a - b')}pub fn twice(a: i32) -> i32 {\n    a * 2\n}\n`, beside));
  // The test uses a constant the fix added, and the code around it is the old code.
  commit('fix: constant', crate(`${added.replace('a + b', '(a - b).min(LIMIT)')}\nuse std::time::{Duration as Wait, Instant};\n#[derive(Clone)]\nstruct Clock(Instant, Wait);\nimpl Drop for Clock {\n    fn drop(&mut self) {}\n}\nconst LIMIT: i32 = 7;\n`, rustTest('limit', 'assert_eq!(add(20, 1), LIMIT);')));
  commit('fix: panic', crate('pub fn add(a: i32, b: i32) -> i32 {\n    a.saturating_add(b)\n}\n', rustTest('ten', 'add(i32::MIN, 1);')));
  commit('fix: signature', crate(added.replace('b: i32)', 'b: i32, c: i32)').replace('a + b', 'a + b + c'), rustTest('three', 'assert_eq!(add(1, 1, 1), 3);')));
  // Its changed signature stops one test from building, and the other still shows the fix.
  const half = (body) => `pub fn half(a: i32) -> i32 {\n    ${body}\n}\n`;
  commit('feat: half', crate(added + half('a'), rustTest('three', 'assert_eq!(add(1, 2), 3);')));
  commit('fix: half', crate(added.replace('b: i32)', 'b: i32, c: i32)').replace('a + b', 'a + b + c') + half('a / 2'), rustTest('three', 'assert_eq!(add(1, 1, 1), 3);') + rustTest('halves', 'assert_eq!(half(4), 2);')));
  const { status, report, verdicts } = prove();
  assert.equal(status, 1);
  assert.deepEqual(verdicts, ['proven', 'passes', 'new-only', 'skipped', 'proven', 'proven', 'proven', 'compile', 'proven'], JSON.stringify(report.commits, null, 1));
  assert.equal(report.commits[8].test, 'tests::halves');
  assert.equal(report.commits[0].test, 'tests::three');
  assert.match(report.commits[7].reason, /this function takes 2 arguments but 3/);
});

test('a value, a helper or a sample that Rust tests share counts for the tests that use it', (t) => {
  const { commit, prove } = makeRepo(t);
  const add = (body) => `pub fn add(a: i32, b: i32) -> i32 {\n    ${body}\n}\nmod sums;\n#[cfg(test)]\nmod support;\n`;
  const lib = (body, sum, more = '') => crate(add(body), `    const SUM: i32 = ${sum};\n${rustTest('adds', 'assert_eq!(add(1, 2), SUM);')}${more}`);
  const support = (value) => ({ 'src-tauri/src/support.rs': `//! Shared.\n#![cfg(test)]\npub fn expected() -> i32 {\n    ${value}\n}\n` });
  const sample = (value) => ({ 'src-tauri/test-fixtures/sum.txt': String(value) });
  const sums = `#[cfg(test)]\nmod tests {\n${rustTest('helped', 'assert_eq!(crate::add(2, 2), crate::support::expected());')}${rustTest('sampled', 'assert_eq!(crate::add(3, 3).to_string(), include_str!("../test-fixtures/sum.txt"));')}}\n`;
  commit('feat: crate', { 'src-tauri/Cargo.toml': CARGO, 'src-tauri/Cargo.lock': LOCK, 'src-tauri/src/sums.rs': sums, ...lib('a - b', -1), ...support(0), ...sample(0) });
  // The changed test itself shows nothing, and the one that does has the same text as before.
  commit('fix: value', { ...lib('if a == 1 { a + b } else { a - b }', 3, rustTest('zero', 'assert_eq!(add(0, 0), 0);')) });
  commit('fix: helper', { ...lib('if a < 3 { a + b } else { a - b }', 3), ...support(4) });
  commit('fix: sample', { ...lib('a + b', 3), ...sample(6) });
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['proven', 'proven', 'proven'], JSON.stringify(report.commits, null, 1));
  assert.deepEqual(report.commits.map(({ test: name }) => name), ['tests::adds', 'sums::tests::helped', 'sums::tests::sampled']);
});

test('a Rust file that is all tests stays, whether it or, in older commits, its parent says so', (t) => {
  const { commit, prove } = makeRepo(t);
  const wrong = 'pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n';
  const checks = (body) => `use super::*;\n\n#[test]\nfn adds() {\n    ${body}\n}\n`;
  const files = (shipped, parent, name, text) => ({ 'src-tauri/src/sums.rs': `${shipped}\n${parent}mod ${name};\n`, [`src-tauri/src/sums/${name}.rs`]: text });
  commit('feat: crate', { 'src-tauri/Cargo.toml': CARGO, 'src-tauri/Cargo.lock': LOCK, 'src-tauri/src/lib.rs': 'pub mod sums;\n', ...files(wrong, '#[cfg(test)]\n', 'live', checks('assert_eq!(add(0, 0), 0);')) });
  commit('fix: older layout', files(wrong.replace('a - b', 'a + b'), '#[cfg(test)]\n', 'live', checks('assert_eq!(add(1, 2), 3);')));
  // The name tells nothing: this one ships, so a fix of it needs a test.
  const latest = (value) => files(wrong, '#[cfg(test)]\nmod live;\npub ', 'latest', `pub const ONE: i32 = ${value};\n`);
  commit('feat: latest', latest(2));
  commit('fix: shipped', latest(1));
  commit('fix: newer layout', files(wrong.replace('a - b', 'a + b'), '#[cfg(test)]\nmod live;\npub mod latest;\n', 'own', `//! Tests.\n#![cfg(test)]\n${checks('assert_eq!(add(2, 2), 4);')}`));
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['proven', 'none', 'proven'], JSON.stringify(report.commits, null, 1));
  assert.deepEqual([0, 2].map((index) => report.commits[index].test), ['sums::live::adds', 'sums::own::adds']);
});

test('a fix of code that ships is never taken for a change of tests only', (t) => {
  const { root, git, commit, prove } = makeRepo(t);
  const value = (number) => `pub fn value() -> i32 {\n    ${number}\n}\n`;
  const crateWith = (lib, main) => ({ 'src-tauri/Cargo.toml': CARGO, 'src-tauri/Cargo.lock': LOCK, 'src-tauri/src/lib.rs': lib, 'src-tauri/src/main.rs': main });
  const roots = [
    ['#[cfg(test)]\nmod value;\n#[cfg(not(test))]\nmod value;\n', 'fn main() {}\n'],
    ['#[cfg(test)]\nmod value;\n', 'mod value;\nfn main() {}\n'],
    ['#[cfg(test)]\nmod value;\n', 'mod r#value;\nfn main() {}\n'],
  ];
  for (const [index, [lib, main]] of roots.entries()) {
    commit(`feat: roots ${index}`, { ...crateWith(lib, main), 'src-tauri/src/value.rs': value(1) });
    commit(`fix: roots ${index}`, { 'src-tauri/src/value.rs': value(2) });
  }
  const lines = [(number) => `#[test] fn smoke() {} pub fn value() -> i32 { ${number} }\n`, (number) => `pub fn value() -> i32 {\n    #[cfg(test)] hook(); return ${number};\n}\n#[cfg(test)]\nfn hook() {}\n`, (number) => `pub fn value() -> i32 { ${number} } #[test] fn smoke() {}\n`];
  for (const [index, line] of lines.entries()) {
    commit(`feat: line ${index}`, { ...crateWith(line(1), 'fn main() {}\n'), 'src-tauri/src/value.rs': '' });
    commit(`fix: line ${index}`, { 'src-tauri/src/lib.rs': line(2) });
  }
  // In a commit from before the rule that a test file says so itself, its one declaration does.
  commit('feat: tests', { ...crateWith('#[cfg(test)]\nmod value;\n', 'fn main() {}\n'), 'src-tauri/src/value.rs': value(1) });
  commit('fix: tests', { 'src-tauri/src/value.rs': value(2) });
  // The `mod` line is for tests only, and the crate ships the file in another way.
  const [declared, main] = ['#[cfg(test)]\nmod value;\n', 'fn main() {}\n'];
  const paths = [
    crateWith(declared, `#[path = "value.rs"]\nmod live;\n${main}`),
    crateWith(declared, `# [ path = "value.rs" ]\nmod live;\n${main}`),
    crateWith(declared, `include!("value.rs");\n${main}`),
    crateWith(declared, `macro_rules! ship { ($name:ident) => { mod $name; }; }\nship!(value);\n${main}`),
    { ...crateWith(declared, main), 'src-tauri/Cargo.toml': `${CARGO}\n[[bin]]\nname = "other"\npath = "src/value.rs"\n` },
  ];
  for (const [index, files] of paths.entries()) {
    commit(`feat: path ${index}`, { ...files, 'src-tauri/src/value.rs': value(1) });
    commit(`fix: path ${index}`, { 'src-tauri/src/value.rs': value(2) });
  }
  // A test at the usual place of a module does not make the module's new path a change of tests.
  commit('feat: moved', { ...crateWith('mod value;\n', main), 'src-tauri/src/value.rs': `#![cfg(test)]\n${value(1)}`, 'src-tauri/src/old.txt': value(1), 'src-tauri/src/new.txt': value(2) });
  commit('fix: moved', { 'src-tauri/src/lib.rs': '#[path = "new.txt"]\nmod value;\n' });
  // Written straight to the index, since Windows makes no link without a right of its own.
  const blob = (text) => {
    writeFileSync(join(root, '../blob'), text);
    return git('hash-object', '-w', '--no-filters', join(root, '../blob'));
  };
  const staged = (message, mode, text, path) => {
    git('update-index', '--add', '--cacheinfo', `${mode},${blob(text)},${path}`);
    git('commit', '-q', '-m', message);
  };
  // The link has the text that a plain file at its path had in an earlier fix.
  commit('feat: plain', { ...crateWith(declared, main), 'src-tauri/src/value.rs': value(1), 'src-tauri/src/live.rs': 'value.rs' });
  commit('fix: plain', { 'src-tauri/src/value.rs': value(3) });
  commit('feat: link', { 'src-tauri/src/main.rs': `mod live;\n${main}` });
  staged('feat: the link', '120000', 'value.rs', 'src-tauri/src/live.rs');
  staged('fix: link', '100644', value(2), 'src-tauri/src/value.rs');
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['none', 'none', 'none', 'covered', 'covered', 'covered', 'nothing', ...paths.map(() => 'covered'), 'covered', 'nothing', 'covered'], JSON.stringify(report.commits, null, 1));
  assert.match(report.commits[3].reason, /its line 1 has both test code and shipped code/);
  for (const { reason, subject, kind } of report.commits.slice(7)) if (kind) assert.match(reason, /takes in code by a path, a link or a macro/, subject);
});

test('what this machine cannot build is reported apart from what is unproven', (t) => {
  const { commit, prove } = makeRepo(t);
  const missing = { 'src-tauri/Cargo.toml': `${CARGO}\n[dependencies]\nno-such-crate-anywhere = "1"\n` };
  commit('fix: rust', { ...missing, ...crate('pub fn one() -> i32 { 1 }', rustTest('one', 'assert_eq!(super::one(), 1);')) });
  commit('fix: add', PROVEN);
  const { status, report, verdicts } = prove();
  assert.equal(status, 2);
  assert.equal(report.ok, false);
  assert.deepEqual(verdicts, ['unchecked', 'proven']);
  assert.match(report.commits[0].reason, /cargo could not build, which says nothing about the fix/);
});

test('a fix that cannot be read, or that has no commit before it, stops no other', (t) => {
  const { git, commit, prove } = makeRepo(t);
  commit('fix: open', { 'src-tauri/src/lib.rs': 'fn open() {\n' });
  const root = git('commit-tree', 'HEAD^{tree}', '-m', 'fix: root');
  git('merge', '-q', '--allow-unrelated-histories', '-s', 'ours', '-m', 'merge', root);
  commit('fix: add', PROVEN);
  const { status, report, verdicts, stderr } = prove();
  assert.equal(stderr, undefined, 'the run went on');
  assert.equal(status, 2);
  assert.deepEqual([...verdicts].sort(), ['proven', 'unchecked', 'unchecked']);
  assert.match(report.commits.find(({ subject }) => subject === 'fix: open').reason, /lib\.rs:1 cannot be read/);
});

test('changed Rust tests are found by their full name', () => {
  const file = (body, helper = '1') => `fn a() {}\n#[cfg(test)]\nmod tests {\n    mod inner {\n        #[tokio::test]\n        async fn waits() {${body}}\n        #[test]\n        fn same() {}\n        const N: u8 = ${helper};\n    }\n}\n`;
  const path = 'src-tauri/src/vault/mod.rs';
  assert.deepEqual(changedTests(path, file(' x(); '), file('')), ['vault::tests::inner::waits']);
  assert.deepEqual(changedTests(path, file('').replace('fn a() {}', 'fn a() { b() }'), file('')), []);
});

test('the Rust tests that may use changed test code are those of its file, or all when others can reach it', () => {
  const file = (test, shared = '', shipped = '') => `fn a() {${shipped}}\n#[cfg(test)]\nmod tests {\n    ${shared}\n    #[test]\n    fn one() {${test}}\n}\n`;
  const sharing = (now, whole = false) => sharingTests('src-tauri/src/vault.rs', now, file(''), whole);
  assert.deepEqual(sharing(file(' x(); ')), []);
  assert.deepEqual(sharing(file('', '', ' b(); ')), []);
  assert.deepEqual(sharing(file('', 'const N: u8 = 2;')), ['vault::tests::one']);
  assert.deepEqual(sharing(file('', 'pub(crate) const N: u8 = 2;')), [CRATE]);
  assert.deepEqual(sharing(file('', 'impl Default for super::Vault { fn default() -> Self { Self } }')), [CRATE]);
  assert.deepEqual(sharing(`${file('', 'const N: u8 = 2;')}mod other;\n`), [CRATE]);
  assert.deepEqual(sharing(file('', '', '\n    #[cfg(test)]\n    hook();\n')), [CRATE]);
  assert.deepEqual(sharing(file('', 'macro_rules! expected { () => { 2 } }')), [CRATE]);
  const spaced = (text) => file('', `const EXPECTED: &str = "${text}";`);
  assert.deepEqual(sharingTests('src-tauri/src/vault.rs', spaced('a b'), spaced('ab')), ['vault::tests::one']);
  // A sample that reads like a test of the file.
  const sample = (space) => `const EXPECTED: &str = r"${space}#[test]\nfn smoke() {}";\n#[test]\nfn smoke() {}\n`;
  assert.deepEqual(sharingTests('src-tauri/src/vault.rs', sample(' '), sample(''), true), ['vault::smoke']);
  const mixed = (space) => `fn a() {}\n#[cfg(test)]\nmod tests {\n${sample(space)}}\n`;
  assert.deepEqual(sharingTests('src-tauri/src/vault.rs', mixed(' '), mixed(''), false), ['vault::tests::smoke']);
  const nested = (value) => `#[test]\nfn outer() {\n#[test]\nfn inner() { assert_eq!(1, 1); assert_eq!(2, 2); }\n}\nconst EXPECTED: u8 = ${value};\n`;
  assert.deepEqual(sharingTests('src-tauri/src/vault.rs', nested(1), nested(0), true), ['vault::outer', 'vault::inner']);
  assert.deepEqual(sharingTests('src-tauri/src/vault.rs', `#[cfg(test)]\nmod tests {\n${nested(1)}}\n`, `#[cfg(test)]\nmod tests {\n${nested(0)}}\n`, false), ['vault::tests::outer', 'vault::tests::inner']);
  const more = file('').replace('}\n}\n', '}\n\n    #[test]\n    fn two() {}\n}\n');
  assert.deepEqual(sharing(more), []);
  assert.deepEqual(sharing('fn help() {}\n#[test]\nfn two() {}\n', true), ['vault::two']);
});

test('only the import of the very module that lacks something is taken out of a test', () => {
  const tree = join(tmpdir(), 'tree');
  // Each name that went stands in front here.
  const without = (text, errors) => {
    const { text: kept, names } = withoutImport(text, missingImport(errors), join(tree, 'tests/a.test.mjs'), tree);
    return names.map((name) => `<${name}>`).join('') + kept;
  };
  const exported = "SyntaxError: The requested module '../src/a.mjs' does not provide an export named 'sum'";
  const extra = "import { sum as stable } from '../src/a.mjs-extra.mjs';\n";
  assert.equal(without(`import { add, sum } from '../src/a.mjs';\n${extra}`, exported).replace(/ +/g, ' '), `<sum>import { add, } from '../src/a.mjs';\n${extra}`);
  const file = `Error [ERR_MODULE_NOT_FOUND]: Cannot find module '${join(tree, 'src/a.mjs')}' imported from x`;
  const others = "import { b } from '../src/more/a.mjs';\nconst text = readFileSync('src/a.mjs-extra.mjs');\n";
  const gone = "import { c } from '../src/a.mjs';\nconst own = readFileSync('src/a.mjs');\n";
  assert.equal(without(gone + others, file).replace(/>\s+/, '>'), `<c><own>${others}`);
  // Text that looks like an import is no import.
  const samples = "const samples = [`\nimport { sum, add } from '../src/a.mjs';\nconst own = readFileSync('src/a.mjs');\n`];\n/*\nimport { sum } from '../src/a.mjs';\n*/\n";
  for (const errors of [exported, file]) assert.equal(without(samples, errors), samples);
  // Where a statement without a semicolon ends, and what else a declaration brings, is not guessed.
  const open = "import { add } from '../src/a.mjs'\nconst { sum } = { sum: 42 };\n";
  assert.equal(without(`${open}import { one as sum, sum as added } from '../src/a.mjs'\n`, exported).replace(/ +/g, ' '), `<added>${open}import { one as sum, } from '../src/a.mjs'\n`);
  assert.equal(without("import { add } from '../src/a.mjs'\nconst own = 1;\n", file).replace(/>\s+/, '>'), '<add>const own = 1;\n');
  for (const kept of ["const size = 1\nconst own = readFileSync('src/a.mjs');\n", "const size = 1, own = readFileSync('src/a.mjs');\n", "const size = () => {\n  one();\n}\nconst own = readFileSync('src/a.mjs');\n"]) {
    assert.match(without(kept, file), /^(?:<own>)?const size = (?:1|\(\) => \{\n  one\(\);\n\})/, kept);
  }
  assert.equal(without("const size = 1, own = readFileSync('src/a.mjs');\n", file), "const size = 1, own = readFileSync('src/a.mjs');\n");
  assert.equal(without("const files = ['src/a.mjs'];\n", file), "const files = ['src/a.mjs'];\n");
  assert.equal(without("const { a, b: c } = await import(\n  '../src/a.mjs',\n)\n  .then((all) => all);\n", file).trim(), '<a><c>');
  assert.equal(without("import one, { two as three } from '../src/a.mjs';\nimport * as all from '../src/a.mjs';\nimport '../src/a.mjs';\n", file).trim(), '<one><three><all>');
  const filled = "const { a = 1 } = await import('../src/a.mjs');\n";
  assert.equal(without(filled, file), filled);
  const inner = "function register() {\n  {\nconst own = readFileSync('src/a.mjs');\n  }\n}\n";
  assert.equal(without(inner, file), inner);
});

test('a test that could tell that a name went from its file is known by its text and by the code it may share', () => {
  const at = (text, line, column = 1) => mentions('tests/a.test.mjs', text, ['sum', '$x'], line, column);
  const own = "test('one', () => {\n  one();\n});\n";
  assert.equal(at(`import { a } from 'a';\n${own}test('two', () => sum());\nawait test('three', () => {\n  const $x = 1;\n});\n`, 2), false);
  assert.equal(at("test('the sum', () => one());\n", 1), false);
  assert.equal(at('test(`the ${sum}`, () => one());\n', 1), true);
  assert.equal(at(`const summary = 1, assum = x$x;\n${own}`, 2), false);
  for (const use of ['sum()', "delete globalThis['sum']", '`${$x}`']) assert.equal(at(`test('one', () => {\n  ${use};\n});\n`, 1), true, use);
  for (const shared of ['const helper = () => sum;\n', 'function helper() {\n  return $x;\n}\n', "for (const name of ['sum']) test(name, () => {});\n"]) assert.equal(at(shared + own, shared.split('\n').length), true, shared);
  assert.equal(at("describe('all', () => {\n  test('one', () => one());\n  test('two', () => sum());\n});\n", 2, 3), true);
});

test('a text in the code that looks like an import or a module is not changed, so it fails no test', (t) => {
  const { commit, prove } = makeRepo(t);
  const sample = "\nimport { add, sum } from '../src/add.mjs';\n";
  const own = `${testOf('add(3, 0)', 3).replace('{ add }', '{ add, sum }')}test('sum', () => assert.equal(sum(1, 2), 3));\ntest('sample', () => assert.equal(\`${sample}\`.indexOf('sum'), ${sample.indexOf('sum')}));\n`;
  commit('fix: node', { 'src/add.mjs': `${RIGHT}export const sum = add;\n`, 'tests/add.test.mjs': own });
  const text = '\nmod support;\n';
  const lib = (body) => crate(`mod support;\npub const SAMPLE: &str = r"${text}";\npub fn add(a: i32, b: i32) -> i32 {\n    ${body}\n}`, body === 'a + b' ? rustTest('adds', 'assert_eq!(add(3, 0), 3);') + rustTest('sample', `assert_eq!(SAMPLE.len(), ${text.length});`) : '');
  commit('feat: crate', { 'src-tauri/Cargo.toml': CARGO, 'src-tauri/Cargo.lock': LOCK, 'src-tauri/src/support.rs': '#![cfg(test)]\n', ...lib('a - b') });
  commit('fix: rust', lib('a + b'));
  // Without a semicolon the import seems to go on into the next statement, which brings a name of the test itself.
  commit('feat: old', { 'src/add.mjs': WRONG });
  commit('fix: binding', { 'src/add.mjs': `${RIGHT}export const sum = add;\nglobalThis.sum = 42;\n`, 'tests/add.test.mjs': `${testOf('add(3, 0)', 3).replace("add.mjs';", "add.mjs'\nconst { sum } = { sum: 42 };\nimport { sum as added } from '../src/add.mjs';")}test('binding', () => assert.equal(typeof sum, 'number'));\ntest('sum', () => assert.equal(added(1, 2), 3));\n` });
  // Nothing else of that name, and no other value, stands in for the one that went.
  commit('feat: older', { 'src/add.mjs': WRONG });
  commit('fix: global', { 'src/add.mjs': `${RIGHT}export const sum = 42;\nglobalThis.sum = 42;\n`, 'tests/add.test.mjs': `${testOf('add(3, 0)', 3).replace('{ add }', '{ add, sum }')}test('global', () => assert.equal(typeof sum, 'number'));\n` });
  commit('feat: oldest', { 'src/add.mjs': `${WRONG}export const right = false;\n` });
  commit('fix: fallback', { 'src/add.mjs': `${RIGHT}export const right = true;\nexport const sum = true;\n`, 'tests/add.test.mjs': `${testOf('add(3, 0)', 3).replace('{ add }', '{ add, right, sum }')}test('fallback', () => assert.equal((typeof sum === 'string' && sum) || right, true));\n` });
  commit('feat: eldest', { 'src/add.mjs': WRONG });
  commit('fix: cleanup', { 'src/add.mjs': `${RIGHT}export const sum = 42;\nglobalThis.sum = 42;\n`, 'tests/add.test.mjs': `${testOf('add(3, 0)', 3).replace('{ add }', '{ add, sum }')}test('cleanup', () => assert.equal(Reflect.deleteProperty(globalThis, 'sum'), true));\ntest('exists', () => assert.ok('sum' in globalThis));\ntest('sum', () => assert.equal(sum, 42));\n` });
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, ['import', 'passes', 'import', 'import', 'import', 'import'], JSON.stringify(report.commits, null, 1));
});

test('a brace in the type a Rust helper returns is not taken for its body', () => {
  const text = 'fn a() {}\n#[cfg(test)]\nmod tests {\n    fn help() -> [u8; { 1 }] {\n        super::b()\n    }\n    #[test]\n    fn one() {}\n}\n';
  const kept = withoutBroken('src-tauri/src/a.rs', text, [{ message: 'cannot find function `b`', line: 5 }], false);
  assert.ok(kept && !kept.includes('super::b()') && kept.includes('fn one() {}'), String(kept));
});

test('a fix is not taken out where a Rust test could fail only because code moved', (t) => {
  const { commit, prove } = makeRepo(t);
  const value = (number, name = 'value') => `macro_rules! ${name} { () => { ${number} } }\n`;
  const add = (body) => `pub fn add(a: i32, b: i32) -> i32 {\n    ${body}\n}\n`;
  const tests = (text) => `#[cfg(test)]\nmod tests {\n${text}}\n`;
  const adds = rustTest('adds', 'assert_eq!(super::add(1, 2), 3);');
  const lib = (text) => ({ 'src-tauri/Cargo.toml': CARGO, 'src-tauri/Cargo.lock': LOCK, 'src-tauri/src/lib.rs': text });
  const refused = (name, before, after, reason, help = '', oldHelp = help) => {
    const files = (text, helper) => ({ ...lib(text), 'src-tauri/src/help.rs': helper, 'tests/at.txt': '#[track_caller]\npub fn at() -> u32 {\n    std::panic::Location::caller().line()\n}\n' });
    commit(`feat: ${name}`, files(before, oldHelp));
    commit(`fix: ${name}`, files(after, help));
    return reason;
  };
  const macro = /macro outside its functions/;
  const hook = /where the hook belongs/;
  const line = /because src-tauri\/src\/(?:lib|help)\.rs asks for a line of code/;
  // In each the test passes without the fix where it stands, and fails where it would have to go.
  const reasons = [
    refused('tests between two macros', `${value(0)}${value(1)}${add('a - b')}`, `${value(0)}${tests(rustTest('first', 'assert_eq!(value!(), 0);'))}${value(0)}${add('a + b')}`, macro),
    refused('macro of the tests', `${value(0)}pub fn b() -> i32 {\n    value!()\n}\n${add('a - b')}`, `${value(0)}#[cfg(test)]\n#[doc = concat! { "a" }]\n${value(1)}pub fn b() -> i32 {\n    value!()\n}\n${add('a + b')}${tests(rustTest('own', 'assert_eq!(super::b(), 1);'))}`, macro),
    refused('import between two macros', `${value(0)}${value(1)}${add('a - b')}`, `${value(0)}use value as chosen;\n${value(1)}${add('a + b')}${tests(rustTest('first', 'assert_eq!(super::chosen!(), 0);'))}`, macro),
    refused('macro of the old code', `${value(1)}${add('a - b')}`, `${add('a + b')}${tests(adds)}`, macro),
    refused('macro of a module', `mod help {}\n${add('a - b')}`, `#[macro_use]\nmod help {\n    ${value(0)}}\n${add('a + b')}${tests(adds)}`, macro),
    ...[
      ['', 'std::line!()'], ['use std::{line as at};\n    ', 'at!()'], ['use core::line as at;\n    ', 'at!()'], ['', 'std::panic::Location::caller().line()'],
      ['use std::panic as p;\n    use p::Location as Here;\n    ', 'Here::caller().line()'],
      ['', 'std::panic::Location::r#caller().line()'],
      ['', '{ use std::panic as p; use std::sync::atomic::*; static AT: AtomicU32 = AtomicU32::new(0); p::set_hook(Box::new(|info| AT.store(p::PanicHookInfo::location(info).unwrap().r#line(), Ordering::SeqCst))); let _ = p::catch_unwind(|| panic!()); let _ = p::take_hook(); AT.load(Ordering::SeqCst) }'],
    ].flatMap(([use, own], index) => [
      refused(`line of a test ${index}`, `pub fn zero() -> i32 {\n    0\n}\n${add('a - b')}`, `${tests(`    ${use}${rustTest('own_line', `assert_eq!(${own}, ${use.split('\n').length + 4});`)}`)}pub fn zero() -> i32 {\n    0\n}\n${add('a + b')}`, line),
      refused(`line of a new item ${index}`, add('a - b'), `${use}pub fn source_line() -> u32 { ${own} }\n${add('a + b')}${tests(rustTest('first', `assert_eq!(super::source_line(), ${use.split('\n').length});`))}`, line),
    ]),
    refused('line from a helper', `mod help;\n${add('a - b')}`, `mod help;\n${tests(rustTest('helped', 'assert_eq!(crate::help::at(), 6);'))}${add('a + b')}`, line, '#[track_caller]\npub fn at() -> u32 {\n    std::panic::Location::caller().line()\n}\n'),
    refused('line from a macro', `mod help;\n${add('a - b')}`, `mod help;\n${tests(rustTest('helped', 'assert_eq!(crate::at!(), 6);'))}${add('a + b')}`, line, 'mod inner {\n    #[macro_export]\n    macro_rules! at { () => { line!() } }\n}\n'),
    refused('line from a path', `mod help;\n${add('a - b')}`, `mod help;\n${tests(rustTest('helped', 'assert_eq!(crate::help::inner::at(), 6);'))}${add('a + b')}`, /help\.rs takes in code by a path/, '#[path = "../../tests/at.txt"]\npub mod inner;\n'),
    refused('line from an include', `mod help;\n${add('a - b')}`, `mod help;\n${tests(rustTest('helped', 'assert_eq!(crate::help::at(), 6);'))}${add('a + b')}`, /help\.rs takes in code by a path/, 'include!("../../tests/at.txt");\n'),
    refused('line in the old code', `pub fn at() -> u32 { line!() }\n${add('a - b')}`, `pub fn at() -> u32 { 1 }\n${add('a + b')}${tests(adds)}`, line),
    ...['#[path = "../../tests/at.txt"]\nmod inner;\npub use inner::at;\n', 'include!("../../tests/at.txt");\n', '#[track_caller]\npub fn at() -> u32 {\n    std::panic::Location::caller().line()\n}\n'].map((oldHelp, index) => refused(`old helper ${index}`,
      `mod help;\n${add('a - b')}`, `mod help;\n${tests(rustTest('helped', 'assert_eq!(crate::help::at(), 6);'))}${add('a + b')}`, index < 2 ? /help\.rs takes in code by a path/ : line, 'pub fn at() -> u32 { 6 }\n', oldHelp)),
    ...['3', '9'].map((last) => refused(`hook before ${last}`,
      'pub fn log() -> Vec<u8> {\n    let mut log = vec![];\n    log.push(1);\n    log.push(4);\n    log\n}\n',
      `pub fn log() -> Vec<u8> {\n    let mut log = vec![];\n    log.push(2);\n    #[cfg(test)]\n    log.push(9);\n    log.push(${last});\n    log\n}\n${tests(rustTest('second', 'assert_eq!(super::log()[1], 9);'))}`, hook)),
    refused('hook for a line', 'pub fn log() -> u8 {\n    let mut n = 1;\n    n += 1;\n    n\n}\n', `pub fn log() -> u8 {\n    let mut n = 1;\n    #[cfg(test)]\n    n.clone_from(&5);\n    n\n}\n${tests(rustTest('five', 'assert_eq!(super::log(), 5);'))}`, hook),
  ];
  // Macros inside functions and modules, and a hook with the changed lines on one side, are in nobody's way.
  const inside = (body, hooks) => `pub fn add(a: i32, b: i32) -> i32 {\n    ${value('$x').replace('()', '($x:expr)').trim()}\n    value!(${body})${hooks}\n}\n`;
  commit('feat: inside', lib(inside('a - b', '')));
  commit('fix: inside', lib(`${inside('a + b', '')}#[cfg(test)]\nmod tests {\n    ${value(3)}${rustTest('adds', 'assert_eq!(super::add(1, 2), value!());')}}\n`));
  commit('feat: one side', lib(add('let sum = a - b;\n    sum')));
  commit('fix: one side', lib(`${add('let sum = a + b;\n    #[cfg(test)]\n    HOOK.with(|hook| hook.set(true));\n    sum')}#[cfg(test)]\nthread_local! {\n    static HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };\n}\n${tests(adds)}`));
  const log = (lines) => `pub fn log() -> Vec<u8> {\n    let mut log = vec![];\n${lines}    log\n}\n`;
  const push = (number) => `    #[cfg(test)]\n    log.push(${number});\n`;
  commit('feat: both sides', lib(log('    log.push(1);\n')));
  commit('fix: both sides', lib(`${log(`\n${push(8)}    log.push(2);\n${push(9)}`)}${tests(rustTest('order', 'assert_eq!((super::log()[0], super::log()[2]), (8, 9));') + rustTest('logs', 'assert_eq!(super::log()[1], 2);'))}`));
  const { report, verdicts } = prove();
  assert.deepEqual(verdicts, [...reasons.map(() => 'covered'), 'proven', 'proven', 'proven'], JSON.stringify(report.commits, null, 1));
  assert.equal(report.commits.at(-1).test, 'tests::logs');
  for (const [index, reason] of reasons.entries()) assert.match(report.commits[index].reason, reason, report.commits[index].subject);
});

test('where a Rust test panicked is read from what cargo prints', () => {
  const output = `running 3 tests
test a::one ... FAILED
test a::two - should panic ... FAILED
test a::three ... ok

failures:

---- a::one stdout ----

thread '<unnamed>' (12) panicked at src/b.rs:1:1:
in a worker

thread 'a::one' (11) panicked at src/a.rs:9:5:
assertion failed: x
note: run with \`RUST_BACKTRACE=1\`

---- a::two stdout ----
note: test did not panic as expected at src/a.rs:20:8

failures:
    a::one
    a::two
`;
  assert.deepEqual(readResults(output).map(({ name, result, at, should, message }) => [name, result, at, should, message.split('\n')[0]]), [
    ['a::one', 'failed', 'src/a.rs:9', false, 'assertion failed: x'],
    ['a::two', 'failed', undefined, true, 'note: test did not panic as expected at src/a.rs:20:8'],
    ['a::three', 'passed', undefined, false, ''],
  ]);
});
