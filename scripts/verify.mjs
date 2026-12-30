// Runs every check of the project in order and records what passed on which code.
//
//   pnpm verify                    run the checks; stop at the first that fails
//   node scripts/verify.mjs --has  exit 0 when the code of HEAD has passed on this system
//   node scripts/verify.mjs --tests  run the tests only and record nothing, as CI does on Windows
//
// The list of known mistakes names tests that stop them. Each must pass in this run: a skipped, ignored or
// unregistered one proves nothing. `test:<name>` must pass on Linux and `test@windows:<name>` on Windows.
//
// The record is <git dir>/sb-verify/<codehash>-<platform>.json. Its hash leaves out docs/ and Markdown,
// so a commit that only changes documents keeps the record of the code under it. The record holds the names
// of the tests that passed, and `--has` compares them with the list as HEAD has it.
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { stripVTControlCharacters } from 'node:util';

const STEPS = ['guard', 'check', 'test', 'test:rust', 'lint:rust', 'build'];
// Everything else counts as code.
const FORMS = 'docs/agents/defects/forms.json';
const CITES = process.platform === 'win32' ? 'test@windows:' : 'test:';
// The reporter in package.json's `test` writes this file.
const NODE_TESTS = 'node_modules/.passed-tests.jsonl';
const isDocument = (path) => path.startsWith('docs/') || path.endsWith('.md');

function git(...args) {
  const { status, stdout, stderr, error } = spawnSync('git', args, { encoding: 'utf8', maxBuffer: 2 ** 28 });
  if (error || status !== 0) throw new Error(`git ${args[0]} failed: ${error?.message ?? stderr.trim()}`);
  return stdout;
}

/** The commit, the hash of its code and whether the working tree holds other code. */
function readCode() {
  const tree = git('ls-tree', '-r', '-z', '--full-tree', 'HEAD').split('\0').filter((entry) => entry && !isDocument(entry.slice(entry.indexOf('\t') + 1)));
  const edited = git('status', '--porcelain', '-z', '--untracked-files=all', '--no-renames').split('\0').filter((entry) => entry && !isDocument(entry.slice(3)));
  return { head: git('rev-parse', 'HEAD').trim(), codehash: createHash('sha256').update(tree.join('\n')).digest('hex').slice(0, 32), dirty: edited.length > 0 };
}
const recordPath = (codehash) => join(resolve(git('rev-parse', '--git-common-dir').trim()), 'sb-verify', `${codehash}-${process.platform}.json`);

/** What node --test and cargo test say they ran. Cargo prints one line for each test binary. */
function testCounts(output) {
  const total = (pattern) => [...output.matchAll(pattern)].reduce((sum, match) => sum + Number(match[1]), 0);
  const counts = {
    passed: total(/^(?:ℹ|#) pass (\d+)/gm) + total(/^test result: .*?(\d+) passed/gm),
    failed: total(/^(?:ℹ|#) fail (\d+)/gm) + total(/^test result: .*?(\d+) failed/gm),
    skipped: total(/^(?:ℹ|#) skipped (\d+)/gm) + total(/^test result: .*?(\d+) ignored/gm),
  };
  return counts.passed + counts.failed + counts.skipped ? counts : undefined;
}

/** The names of the tests that passed. One that was also skipped somewhere does not count. */
function passedTests(step, output) {
  const results = step === 'test'
    ? readFileSync(NODE_TESTS, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line))
    : [...stripVTControlCharacters(output).matchAll(/^test (?:\S+::)?(\w+)(?: - should panic)? \.\.\. (ok|ignored)\b/gm)].map(([, name, result]) => ({ name, passed: result === 'ok' }));
  const missed = new Set(results.filter(({ passed }) => !passed).map(({ name }) => name));
  const names = [...new Set(results.map(({ name }) => name))].filter((name) => !missed.has(name));
  if (!names.length) throw new Error(`no passed test could be read from ${step}`);
  return names;
}

/** What the list of known mistakes rests on and did not pass. */
function unproven(list, tests) {
  const passed = new Set(tests);
  const missing = JSON.parse(list).forms.flatMap(({ id, block }) => (block?.by ?? []).filter((by) => by.startsWith(CITES) && !passed.has(by.slice(CITES.length))).map((by) => `  ${id}: ${by}`));
  if (missing.length) console.log(`verify: ${FORMS} rests on tests that did not pass here:\n${missing.join('\n')}`);
  return missing.length > 0;
}

function runStep(name) {
  const started = Date.now();
  return new Promise((done) => {
    // On Windows pnpm is a `.cmd` shim, which only a shell can start.
    const child = spawn(`pnpm run ${name}`, { shell: true, stdio: ['inherit', 'pipe', 'pipe'] });
    let output = '';
    child.stdout.on('data', (chunk) => { process.stdout.write(chunk); output += chunk; });
    child.stderr.on('data', (chunk) => process.stderr.write(chunk));
    child.on('error', (error) => { console.error(error.message); done({ step: { name, exit: 1, seconds: 0 }, output }); });
    child.on('close', (code) => done({ step: { name, exit: code ?? 1, seconds: Math.round((Date.now() - started) / 100) / 10, tests: testCounts(output) }, output }));
  });
}

function hasRecord() {
  const { codehash, head } = readCode();
  let record;
  try {
    record = JSON.parse(readFileSync(recordPath(codehash), 'utf8'));
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }
  const passed = record?.passed === true && !unproven(git('show', `HEAD:${FORMS}`), record.tests);
  console.log(passed ? `verify: passed on ${record.head.slice(0, 9)}, the same code as ${head.slice(0, 9)}` : `verify: no passing record for ${head.slice(0, 9)}`);
  return passed ? 0 : 1;
}

async function verify(testsOnly) {
  // CI unpacks the repository without its history. Anywhere else a missing repository is an error.
  const noHistory = !testsOnly && process.env.CI && spawnSync('git', ['rev-parse', '--git-dir']).status !== 0;
  if (noHistory) console.log('verify: guard skipped and nothing recorded, because this CI checkout has no git history. The CI job `guards` runs it.');
  const code = noHistory || testsOnly ? null : readCode();
  const steps = [];
  const tests = [];
  rmSync(NODE_TESTS, { force: true });
  for (const name of testsOnly ? ['test', 'test:rust'] : STEPS) {
    if (name === 'guard' && noHistory) continue;
    console.log(`\nverify: ${name}`);
    const { step, output } = await runStep(name);
    steps.push(step);
    if (step.exit !== 0) break;
    if (name.startsWith('test')) tests.push(...passedTests(name, output));
  }
  const passed = steps.every(({ exit }) => exit === 0);
  console.log(`\nverify: ${passed ? 'passed' : `failed at ${steps.at(-1).name}`}`);
  const exit = passed && !unproven(readFileSync(FORMS, 'utf8'), tests) ? 0 : 1;
  if (!code) return exit;

  const after = readCode();
  if (code.dirty || after.dirty || after.codehash !== code.codehash) {
    console.log('verify: nothing recorded, because the working tree holds code that HEAD does not. Commit it and run again.');
    return exit;
  }
  const path = recordPath(code.codehash);
  mkdirSync(join(path, '..'), { recursive: true });
  writeFileSync(path, `${JSON.stringify({ ...code, platform: process.platform, at: new Date().toISOString(), passed, steps, tests }, null, 2)}\n`);
  console.log(`verify: recorded in ${path}`);
  return exit;
}

try {
  const [option, ...rest] = process.argv.slice(2);
  if (rest.length || (option && !['--has', '--tests'].includes(option))) throw new Error(`unexpected argument: ${rest[0] ?? option}`);
  process.exitCode = option === '--has' ? hasRecord() : await verify(Boolean(option));
} catch (error) {
  console.error(`verify: ${error.message}`);
  process.exitCode = 2;
}
