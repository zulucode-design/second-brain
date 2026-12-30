// Runs every check of the project in order and records what passed on which code.
//
//   pnpm verify                    run the checks; stop at the first that fails
//   node scripts/verify.mjs --has  exit 0 when the code of HEAD has passed on this system
//
// The record is <git dir>/sb-verify/<codehash>-<platform>.json. Its hash leaves out docs/ and Markdown,
// so a commit that only changes documents keeps the record of the code under it.
import { spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';

const STEPS = ['guard', 'check', 'test', 'test:rust', 'lint:rust', 'build'];
// Everything else counts as code. The list of known mistakes is a document too, and CI's guard job checks it.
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

function runStep(name) {
  const started = Date.now();
  return new Promise((done) => {
    // On Windows pnpm is a `.cmd` shim, which only a shell can start.
    const child = spawn(`pnpm run ${name}`, { shell: true, stdio: ['inherit', 'pipe', 'pipe'] });
    let output = '';
    child.stdout.on('data', (chunk) => { process.stdout.write(chunk); output += chunk; });
    child.stderr.on('data', (chunk) => process.stderr.write(chunk));
    child.on('error', (error) => { console.error(error.message); done({ name, exit: 1, seconds: 0 }); });
    child.on('close', (code) => done({ name, exit: code ?? 1, seconds: Math.round((Date.now() - started) / 100) / 10, tests: testCounts(output) }));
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
  const passed = record?.passed === true;
  console.log(passed ? `verify: passed on ${record.head.slice(0, 9)}, the same code as ${head.slice(0, 9)}` : `verify: no passing record for ${head.slice(0, 9)}`);
  return passed ? 0 : 1;
}

async function verify() {
  // CI unpacks the repository without its history. Anywhere else a missing repository is an error.
  const noHistory = process.env.CI && spawnSync('git', ['rev-parse', '--git-dir']).status !== 0;
  if (noHistory) console.log('verify: guard skipped and nothing recorded, because this CI checkout has no git history. The CI job `guards` runs it.');
  const code = noHistory ? null : readCode();
  const steps = [];
  for (const name of STEPS) {
    if (name === 'guard' && noHistory) continue;
    console.log(`\nverify: ${name}`);
    steps.push(await runStep(name));
    if (steps.at(-1).exit !== 0) break;
  }
  const passed = steps.every(({ exit }) => exit === 0);
  console.log(`\nverify: ${passed ? 'passed' : `failed at ${steps.at(-1).name}`}`);
  if (!code) return passed ? 0 : 1;

  const after = readCode();
  if (code.dirty || after.dirty || after.codehash !== code.codehash) {
    console.log('verify: nothing recorded, because the working tree holds code that HEAD does not. Commit it and run again.');
    return passed ? 0 : 1;
  }
  const path = recordPath(code.codehash);
  mkdirSync(join(path, '..'), { recursive: true });
  writeFileSync(path, `${JSON.stringify({ ...code, platform: process.platform, at: new Date().toISOString(), passed, steps }, null, 2)}\n`);
  console.log(`verify: recorded in ${path}`);
  return passed ? 0 : 1;
}

try {
  const [option, ...rest] = process.argv.slice(2);
  if (rest.length || (option && option !== '--has')) throw new Error(`unexpected argument: ${rest[0] ?? option}`);
  process.exitCode = option ? hasRecord() : await verify();
} catch (error) {
  console.error(`verify: ${error.message}`);
  process.exitCode = 2;
}
