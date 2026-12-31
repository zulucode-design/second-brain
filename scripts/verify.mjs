// Runs every check of the project in order and records what passed on which code.
//
//   pnpm verify                    run the checks; stop at the first that fails
//   node scripts/verify.mjs --has  exit 0 when the code of HEAD has passed on this system
//   node scripts/verify.mjs --tests  run the tests only and record nothing, as CI does on Windows
//
// The list of known mistakes names tests that stop them. Each must pass in this run: a skipped, ignored or
// unregistered one proves nothing. `test:<name>` must pass on Linux and `test@windows:<name>` on Windows. The name is
// whole, so that no other test can stand in: `vault::import::tests::it_holds` or `tests/a.test.mjs > a group > it holds`.
//
// The record is <git dir>/sb-verify/<codehash>-<platform>.json. Its hash leaves out what no check reads: docs/ but its
// scripts, and Markdown outside the source folders. So a commit of documents keeps the record of the code under it. The record holds the names
// of the tests that passed, and `--has` compares them with the list as HEAD has it.
//
// It guards against an honest slip, such as an edit during the run. It is no proof against someone who tricks it:
// for that CI runs the same checks on a checkout of its own.
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { existsSync, lstatSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { stripVTControlCharacters } from 'node:util';

const STEPS = ['guard', 'check', 'test', 'test:rust', 'lint:rust', 'build'];
// Everything else counts as code.
const FORMS = 'docs/agents/defects/forms.json';
const CITES = process.platform === 'win32' ? 'test@windows:' : 'test:';
const isDocument = (path) => (path.startsWith('docs/') ? !/\.(?:[cm]?[jt]s|svelte)$/.test(path) : path.endsWith('.md') && !/^(?:src|src-tauri|tests|scripts|static)\//.test(path));

function git(...args) {
  const { status, stdout, stderr, error } = spawnSync('git', args, { encoding: 'utf8', maxBuffer: 2 ** 28 });
  if (error || status !== 0) throw new Error(`git ${args[0]} failed: ${error?.message ?? stderr.trim()}`);
  return stdout;
}

/** The commit, the hash of its code and whether the working tree holds other code, also where git was told not to look. */
function readCode() {
  const tree = git('ls-tree', '-r', '-z', '--full-tree', 'HEAD').split('\0').filter((entry) => entry && !isDocument(entry.slice(entry.indexOf('\t') + 1)));
  const edited = git('status', '--porcelain', '-z', '--untracked-files=all', '--no-renames').split('\0').filter((entry) => entry && !isDocument(entry.slice(3)));
  return { head: git('rev-parse', 'HEAD').trim(), codehash: createHash('sha256').update(tree.join('\n')).digest('hex').slice(0, 32), dirty: edited.length > 0 || /^(?!H )/m.test(git('ls-files', '-v').trim()) };
}

/** Whether node_modules was installed from another lockfile than this one. */
function otherPackages() {
  const installed = 'node_modules/.pnpm/lock.yaml';
  return git('ls-files', 'pnpm-lock.yaml') !== '' && (!existsSync(installed) || readFileSync(installed, 'utf8') !== readFileSync('pnpm-lock.yaml', 'utf8').replace(/\r\n/g, '\n'));
}

/**
 * When each file of the code, its folders below the root and the list of installed packages last changed, so that an
 * edit taken back still shows, also one made by moving a folder away and back.
 */
function lastWritten() {
  const files = git('ls-files', '-z', '--full-name', ':/').split('\0').filter((path) => path && !isDocument(path));
  const folders = new Set();
  for (const file of files) for (let folder = dirname(file); folder !== '.' && !folders.has(folder); folder = dirname(folder)) folders.add(folder);
  return [...files, ...folders, 'node_modules/.pnpm/lock.yaml'].map((path) => {
    const { ctimeMs, ino } = lstatSync(path, { throwIfNoEntry: false }) ?? {};
    return `${path} ${ctimeMs} ${ino}`;
  }).join('\n');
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

/** A Node test's file, groups and name in one. */
function joined(parts) {
  if (parts.some((part) => /(?:^|\s)>(?:\s|$)/.test(part))) throw new Error(`rename the test ${JSON.stringify(parts)}: a ">" on its own stands between a file, its groups and the name`);
  return parts.join(' > ');
}

/** The names of the tests that passed. One that was also skipped somewhere does not count. */
function passedTests(step, output, listed) {
  const results = step === 'test'
    ? readFileSync(listed, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line)).map(({ name, passed }) => ({ name: joined(name), passed }))
    : [...stripVTControlCharacters(output).matchAll(/^test ([\w:]+)(?: - should panic)? \.\.\. (ok|ignored)\b/gm)].map(([, name, result]) => ({ name, passed: result === 'ok' }));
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

function runStep(name, listed) {
  const started = Date.now();
  return new Promise((done) => {
    // On Windows pnpm is a `.cmd` shim, which only a shell can start.
    const child = spawn(`pnpm run ${name}`, { shell: true, stdio: ['inherit', 'pipe', 'pipe'], env: { ...process.env, SB_PASSED_TESTS: listed } });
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
  const written = noHistory || testsOnly ? null : lastWritten();
  const code = written && readCode();
  const stale = code && otherPackages();
  const steps = [];
  const tests = [];
  let changed = false;
  // The reporter in package.json's `test` writes here, a file of this run alone.
  const own = mkdtempSync(join(tmpdir(), 'sb-verify-'));
  process.on('exit', () => rmSync(own, { recursive: true, force: true }));
  const listed = join(own, 'passed-tests.jsonl');
  for (const name of testsOnly ? ['test', 'test:rust'] : STEPS) {
    if (name === 'guard' && noHistory) continue;
    console.log(`\nverify: ${name}`);
    const { step, output } = await runStep(name, listed);
    steps.push(step);
    // An edit that is taken back before the end was still in what the steps saw. A new file that came and went within one step is not seen.
    if (code) { const now = readCode(); changed ||= now.dirty || now.codehash !== code.codehash; }
    if (step.exit !== 0) break;
    if (name.startsWith('test')) tests.push(...passedTests(name, output, listed));
  }
  const passed = steps.every(({ exit }) => exit === 0);
  console.log(`\nverify: ${passed ? 'passed' : `failed at ${steps.at(-1).name}`}`);
  const exit = passed && !unproven(readFileSync(FORMS, 'utf8'), tests) ? 0 : 1;
  if (!code) return exit;

  if (stale) {
    console.log('verify: nothing recorded, because node_modules does not hold the packages of pnpm-lock.yaml. Run `pnpm install` and then this again.');
    return exit;
  }
  if (code.dirty || changed || lastWritten() !== written) {
    console.log('verify: nothing recorded, because the working tree holds code that HEAD does not, or a file was written during the run. Commit it and run again.');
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
