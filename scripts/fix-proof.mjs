// Proves that the test of a fix fails without the fix.
//
//   pnpm fix-proof                 every commit of type `fix` between the merge base with origin/main and HEAD
//   pnpm fix-proof --base <ref>    start after another commit
//   pnpm fix-proof --head <ref>    stop at another commit
//   pnpm fix-proof --exceptions    list the fixes excused by a trailer, and run nothing
//   --json                         print one JSON object, for scripts
//
// Exit code: 0 when each fix is proven or excused, 1 when one is not, 2 when the check could not run, for
// all or for one of them.
//
// Each fix is checked out in a temporary folder, twice or more. Of the tests its commit changed, one must pass there
// and fail on an assertion once every file that is not a test is as it was before the fix. The others may do as they
// like. In Rust any panic counts, that of an `unwrap` in the test too. When a fix adds a file, that test must also
// fail with the file there. When the tests need something the fix added, they run once more with the new files
// and items in place but unused, so that a fix is still proven by the code that was there before. When all this
// shows nothing and the commit also changed what tests share, such as a helper, a constant or a sample, every test
// that may use it runs: those of the file, or all of them. Rust builds go to CARGO_TARGET_DIR or src-tauri/target, as
// those of `pnpm test:rust`.
//
// A fix without such a test says why in a trailer, `Fix-Proof: none, <reason>`, on one line or with the further lines
// indented. Published commits cannot change, so
// a later commit may carry `Fix-Proof-For: <sha> none, <reason>`, or `Fix-Proof-For: <sha>` when its own tests prove
// the older fix. Proofs are kept in <git common dir>/sb-fix-proof, because the result of a commit never changes.
//
// It cannot see a fix whose commit has another type, nor a test that fails for a reason other than the defect,
// such as a race, a port in use, or something the fix added when the test itself catches that error. The more tests
// run, the likelier is such a race, so look at the test it names.
//
// Every run of the tests starts from the same state: the files as they were checked out, and an empty home. What they
// leave in node_modules, which is that of this checkout, and in the folder of the Rust builds stays. So a fix that
// changes the installed Node packages is never tried with the old ones. Unless its other changes prove it, it is
// UNCHECKED and needs a trailer. Cargo.toml and Cargo.lock go back like any other file.
//
// The tests run with a home, settings and temporary folder inside the checkout, and without the session bus. On
// Windows that does not hold back code that asks the system: the Credential Manager and the known folders, which the
// app takes its data folders from, are still the user's.
//
// What a test leaves running is ended before the checkout is used again, also after this tool was killed: on Linux by
// the home it was given, unless it took another. Elsewhere it may go on. Then a checkout it still uses is not used
// again, and the run stops or takes another. One that holds nothing there but knows the path of a file in it could
// still write to that file. No test of this repository starts such a program. This tool guards against an honest slip, and
// not against a test that is written to escape it: for that the reviewer reads the test it names.
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join, resolve, sep } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { isDeepStrictEqual, parseArgs } from 'node:util';
import { Checkout, HOME_FOLDERS, run, wasInterrupted } from './fix-proof/checkout.mjs';
import { asksForLine, bodyOf, buildErrors, changedTests, CRATE, isTestFile, markTestModules, oldBody, readResults, sharingTests, takesByPath, testFunctions, withTests, withoutBroken } from './fix-proof/rust.mjs';
import { mentions, missingImport, withoutImport } from './fix-proof/script.mjs';
import { commit, git } from './guard/tree.mjs';

const MINUTE = 60_000;
const own = (path) => fileURLToPath(new URL(path, import.meta.url));
const TOOL = createHash('sha256');
for (const name of ['fix-proof.mjs', 'fix-proof/checkout.mjs', 'fix-proof/reporter.mjs', 'fix-proof/rust.mjs', 'fix-proof/script.mjs', 'guard/source.mjs', 'guard/tree.mjs', 'no-gtk.mjs', 'test-rust.mjs']) TOOL.update(readFileSync(own(name))).update('\0');
const VERSION = TOOL.digest('hex').slice(0, 16);

// The guard reads the list of known mistakes, so that one is not a document.
const isDocument = (path) => (path.startsWith('docs/') || path.endsWith('.md')) && path !== 'docs/agents/defects/forms.json';
const isRust = (path) => path.startsWith('src-tauri/src/') && path.endsWith('.rs');
const isTest = (path) => /^(?:tests|src-tauri\/(?:tests|test-fixtures))\//.test(path);
const isNodeTest = (path) => /^tests\/[^/]+\.test\.mjs$/.test(path);
const short = (sha) => sha.slice(0, 9);
const firstLine = (text) => (text.split('\n').find((line) => line.trim()) ?? '').trim().slice(0, 200);

/** The commits after `base` up to `head`, oldest first, with their trailers. */
function readCommits(base, head) {
  if (git(['rev-parse', '--is-shallow-repository']).toString().trim() !== 'false') throw new Error('this clone has no full history');
  const trailer = (name) => `%(trailers:key=${name},valueonly,unfold,separator=%x1f)`;
  const log = git(['-c', 'log.showSignature=false', 'log', '--topo-order', '--reverse', `--format=%x1e%H%x00%s%x00${trailer('Fix-Proof')}%x00${trailer('Fix-Proof-For')}%x00%b`, `${base}..${head}`]).toString();
  return log.split('\x1e').slice(1).map((entry) => {
    const [sha, subject, proof, proofFor, body, ...rest] = entry.split('\0');
    if (!/^[0-9a-f]{40,64}$/.test(sha) || body === undefined || rest.length) throw new Error(`git printed a commit that cannot be read: ${entry.slice(0, 60)}`);
    const values = (text) => text.split('\x1f').map((value) => value.trim()).filter(Boolean);
    return { sha, subject, own: values(proof), others: values(proofFor), body };
  });
}

/** What the trailers say about each fix: who excuses it, and which later commits prove it. */
function readTrailers(commits, fixes) {
  const notes = [];
  const said = new Map(fixes.map(({ sha }) => [sha, { provers: [] }]));
  for (const { sha, own: values, others, body } of commits) {
    const note = (text) => notes.push(`${short(sha)}: ${text}`);
    const lines = body.match(/^Fix-Proof(?:-For)?:/gim)?.length ?? 0;
    if (lines > values.length + others.length) note('git reads trailers from the last paragraph only, next to Co-Authored-By. A Fix-Proof line elsewhere counts for nothing, and so may one whose reason goes on in a second line that is not indented.');
    else if (/^Fix-Proof(?:-For)?:.*\n(?!\s|[\w-]+:|\(cherry picked |$)/im.test(body)) note('the reason was cut at its first line. Keep it on one line, or indent the lines after it.');
    for (const value of values) {
      const reason = value.match(/^none\s*,\s*(\S.*)$/i)?.[1];
      if (!reason) note(`"Fix-Proof: ${value}" is not "none, <reason>", so it counts for nothing.`);
      else if (said.has(sha)) said.get(sha).excuse ??= { reason, from: sha };
      else note('"Fix-Proof" is on a commit that is not a fix. Use Fix-Proof-For to name another commit.');
    }
    for (const value of others) {
      const [, id, reason] = value.match(/^([0-9a-f]{7,64})(?:\s+none\s*,\s*(\S.*))?$/i) ?? [];
      // An imported commit has a new id, and `git cherry-pick -x` writes the old one into its message.
      const ids = (fix) => [fix.sha, ...[...fix.body.matchAll(/^\(cherry picked from commit ([0-9a-f]+)\)$/gm)].map((match) => match[1])];
      const named = id ? fixes.filter((fix) => ids(fix).some((known) => known.startsWith(id.toLowerCase()))) : [];
      if (!id) note(`"Fix-Proof-For: ${value}" is neither "<sha>" nor "<sha> none, <reason>", so it counts for nothing.`);
      else if (named.length !== 1) note(`"Fix-Proof-For: ${id}" names no fix commit of this branch.`);
      else if (named[0].sha === sha || !isAncestor(named[0].sha, sha)) note(`"Fix-Proof-For: ${id}" must stand on a commit that comes after that fix.`);
      else if (reason) said.get(named[0].sha).excuse ??= { reason, from: sha };
      else said.get(named[0].sha).provers.push(sha);
    }
  }
  return { said, notes };
}

function isAncestor(older, newer) {
  const { status, error } = spawnSync('git', ['merge-base', '--is-ancestor', older, newer]);
  if (error || ![0, 1].includes(status)) throw new Error('git merge-base failed');
  return status === 0;
}

/** What a commit changed, a merge against the branch it was made on: each path with its content and mode before and after, and whether all of it is test code. */
function readChanges(sha) {
  const fields = git(['diff-tree', '-r', '-z', '--raw', '--no-renames', '--no-commit-id', '--full-index', `${sha}^`, sha]).toString().split('\0');
  const blob = (mode, id) => (/^0+$/.test(mode) || mode === '160000' ? null : git(['cat-file', 'blob', id]));
  const changes = [];
  if (fields.some((path) => isRust(path) || path === MANIFEST)) for (const ref of [`${sha}^`, sha]) refusePaths(ref);
  for (let at = 0; at + 1 < fields.length; at += 2) {
    const [oldMode, mode, oldId, id] = fields[at].slice(1).split(' ');
    const path = fields[at + 1];
    const [old, now] = [[oldMode, oldId, `${sha}^`], [mode, id, sha]].map(([itsMode, itsId, ref]) => {
      const bytes = blob(itsMode, itsId);
      return bytes && isRust(path) ? marked(path, bytes, ref) : bytes;
    });
    changes.push({ path, oldMode, mode, old, now, test: isTest(path) || (isRust(path) && isTestFile(path, fileAt(now === null ? `${sha}^` : sha))) });
  }
  return changes;
}

const lf = (bytes) => bytes.toString('utf8').replace(/\r\n/g, '\n');
const fileAt = (ref) => (path) => (git(['ls-tree', '--full-tree', ref, '--', path]).length ? lf(git(['cat-file', 'blob', `${ref}:${path}`])) : undefined);
const marked = (path, bytes, ref) => Buffer.from(markTestModules(path, lf(bytes), fileAt(ref)));

const MANIFEST = 'src-tauri/Cargo.toml';

/** The entries of git's trees, each with its mode, content and path, that take in nothing. */
const plainFiles = new Set();

/** Which Rust files are tests is read from the `mod` lines. Code that is taken in another way could ship a file that looks like a test. */
function refusePaths(ref) {
  const read = fileAt(ref);
  const files = git(['ls-tree', '-r', '-z', '--full-tree', ref, '--', 'src-tauri']).toString().split('\0').filter(Boolean);
  const found = files.find((entry) => {
    if (plainFiles.has(entry)) return false;
    const path = entry.slice(entry.indexOf('\t') + 1);
    const taken = entry.startsWith('120000 ') || (path === MANIFEST && /\bpath["']?\s*=\s*["'][^"']*\.rs["']/.test(read(path))) || (path.endsWith('.rs') && takesByPath(path, read(path)));
    if (!taken) plainFiles.add(entry);
    return taken;
  });
  if (found) throw Object.assign(new Error(`the fix cannot be told from its tests, because ${found.slice(found.indexOf('\t') + 1)} takes in code by a path, a link or a macro`), { kind: 'covered' });
}

const INSTALLED = ['dependencies', 'devDependencies', 'optionalDependencies', 'peerDependencies', 'overrides', 'resolutions', 'pnpm', 'packageManager'];

/** Whether a change alters which Node packages are installed. Cargo needs no such question, because it reads its files anew. */
function changesPackages({ path, old, now }) {
  if (path !== 'package.json') return /^(?:pnpm-lock\.yaml|pnpm-workspace\.yaml|\.npmrc|\.pnpmfile\.c?js|patches\/.*)$/.test(path);
  const [before, after] = [old, now].map((bytes) => (bytes ? JSON.parse(bytes) : {}));
  return INSTALLED.some((name) => !isDeepStrictEqual(before[name], after[name]));
}

/** The hunks between two texts, with starts counted from 0. */
const diffIn = (folder) => (before, after) => {
  const [a, b] = ['before', 'after'].map((name) => join(folder, name));
  writeFileSync(a, before);
  writeFileSync(b, after);
  const { status, stdout, stderr, error } = spawnSync('git', ['diff', '--no-index', '--no-ext-diff', '--no-textconv', '--no-color', '--text', '-U0', a, b], { encoding: 'utf8', maxBuffer: 2 ** 28 });
  if (error || ![0, 1].includes(status)) throw new Error(`git diff failed: ${error?.message ?? stderr}`);
  return [...stdout.matchAll(/^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@/gm)].map((match) => {
    const [start, count, newStart, newCount] = match.slice(1).map((number) => Number(number ?? 1));
    return [count ? start - 1 : start, count, newCount ? newStart - 1 : newStart, newCount];
  });
};

/** `now` with the step from `from` to `to` applied, or null when a later commit changed the same lines. */
function merge(folder, now, from, to) {
  if (from.equals(now)) return to;
  const files = ['now', 'from', 'to'].map((name) => join(folder, name));
  [now, from, to].forEach((bytes, index) => writeFileSync(files[index], bytes));
  const { status, stdout, error } = spawnSync('git', ['merge-file', '-p', '-q', ...files], { maxBuffer: 2 ** 28 });
  if (error) throw error;
  return status === 0 ? stdout : null;
}

/**
 * The changes a fix made to files that are not tests, each with the content it had before, tests kept.
 * `keep` says what it added and stays: 'files' other than Rust, or 'all' new files and Rust items.
 */
function shippedChanges(folder, changes, keep) {
  return changes.filter(({ path, old, test }) => !test && !isDocument(path) && !(old === null && (keep === 'all' || (keep && !isRust(path))))).map((change) => {
    if (!isRust(change.path) || !change.old || !change.now) return { ...change, differs: true };
    const now = lf(change.now);
    const body = oldBody(change.path, now, lf(change.old), diffIn(folder), keep === 'all');
    return { ...change, body, differs: body !== bodyOf(change.path, now) };
  }).filter(({ differs }) => differs);
}

/** A macro or a helper of any Rust file can tell a test its line, and taking the fix out of `moved` changes that. */
function refuseLines(checkout, moved) {
  const source = join(checkout.tree, 'src-tauri/src');
  for (const name of readdirSync(source, { recursive: true }).filter((entry) => entry.endsWith('.rs'))) {
    const text = lf(readFileSync(join(source, name)));
    const why = asksForLine(name, text) ? 'asks for a line of code, and moving the tests changes that' : takesByPath(name, text) && 'takes in code by a path, and that code may ask for a line, which moving the tests changes';
    if (why) throw Object.assign(new Error(`the fix cannot be taken out of ${moved}, because src-tauri/src/${name.replaceAll('\\', '/')} ${why}`), { kind: 'covered' });
  }
}

/** Takes the fix out of the checkout of `prover`, and nothing that a later commit did. */
function takeOut(checkout, shipped, prover) {
  const covered = (what) => Object.assign(new Error(`the fix cannot be taken out, because a later commit ${what}`), { kind: 'covered' });
  const moved = shipped.find(({ body }) => body !== undefined)?.path;
  if (moved) refuseLines(checkout, moved);
  for (const { path, old, now, oldMode, mode, body } of shipped) {
    const target = join(checkout.tree, path);
    if (old === null) {
      rmSync(target, { force: true });
      continue;
    }
    let [bytes, back] = [old, oldMode];
    const [there] = git(['ls-tree', '--full-tree', prover, '--', path]).toString().split(' ');
    if (now === null && there) throw covered(`added ${path} again`);
    if (now !== null) {
      if (!there) throw covered(`removed ${path}`);
      // A mode that the fix left alone is that of the later commit, but not when it made a link of the file or a file of the link.
      if (there !== mode && (oldMode !== mode || [there, mode].includes('120000'))) throw covered(`changed the mode of ${path}`);
      if (oldMode === mode) back = there;
      const present = git(['cat-file', 'blob', `${prover}:${path}`]);
      if (body === undefined) bytes = merge(checkout.folder, present, now, old);
      else {
        const text = marked(path, present, prover).toString();
        const merged = merge(checkout.folder, Buffer.from(`${bodyOf(path, text)}\n`), Buffer.from(`${bodyOf(path, lf(now))}\n`), Buffer.from(`${body}\n`));
        bytes = merged && Buffer.from(withTests(path, merged.toString('utf8'), text));
      }
      if (!bytes) throw covered(`changed the same lines of ${path}`);
    }
    rmSync(target, { force: true });
    mkdirSync(dirname(target), { recursive: true });
    if (back === '120000') symlinkSync(bytes.toString('utf8'), target);
    else {
      writeFileSync(target, bytes);
      chmodSync(target, back === '100755' ? 0o755 : 0o644);
    }
  }
  // The old code may do so where the fix did not.
  if (moved) refuseLines(checkout, moved);
}

/**
 * The environment of a test run: that of the caller, without what ties it to this run or to a git hook. Code without
 * its fix may write where it should not, so it gets a home of its own and no session bus, which leads to the keyring.
 * The tools of the build stay where they are.
 */
function testEnvironment(root, home) {
  const real = process.env;
  const cache = real.XDG_CACHE_HOME || real.LOCALAPPDATA || join(homedir(), process.platform === 'win32' ? 'AppData/Local' : '.cache');
  const set = {
    CARGO_HOME: resolve(real.CARGO_HOME || join(homedir(), '.cargo')),
    RUSTUP_HOME: resolve(real.RUSTUP_HOME || join(homedir(), '.rustup')),
    COREPACK_HOME: resolve(real.COREPACK_HOME || join(cache, 'node/corepack')),
    CARGO_TARGET_DIR: resolve(real.CARGO_TARGET_DIR || join(root, 'src-tauri/target')),
    CARGO_TERM_COLOR: 'never',
    RUST_BACKTRACE: '0',
    HOME: home,
    USERPROFILE: home,
    ...Object.fromEntries(Object.entries(HOME_FOLDERS).map(([name, folder]) => [name, join(home, folder)])),
    DBUS_SESSION_BUS_ADDRESS: `unix:path=${join(home, 'none')}`,
  };
  // Windows takes a name in any case, and two of them would leave the choice to chance.
  const kept = Object.entries(real).filter(([name]) => !(name.toUpperCase() in set) && !/^(?:GIT_.*|NODE_TEST_CONTEXT|HOMEDRIVE|HOMEPATH)$/i.test(name));
  return { ...Object.fromEntries(kept), ...set };
}

/** Runs test files of the checkout. `broken` tells of a file that could not be loaded, and `errors` why. */
async function runFiles(checkout, files, env) {
  const { output, timeout } = await run(process.execPath, ['--test', `--test-reporter=${pathToFileURL(own('fix-proof/reporter.mjs'))}`, '--test-reporter-destination=stdout', ...files], { cwd: checkout.tree, env, limit: 5 * MINUTE });
  if (timeout) return { stopped: 'timeout', detail: 'the run took longer than 5 minutes' };
  const lines = output.split('\n').filter((line) => line.startsWith('{"')).map((line) => JSON.parse(line));
  const errors = lines.filter(({ stderr }) => stderr).map(({ stderr }) => stderr).join('');
  const results = lines.filter(({ result, file }) => result && !file);
  const broken = lines.some(({ file, result }) => file && result === 'failed');
  const detail = firstLine(errors.match(/^(?:\w*Error\b.*|error: .*)$/m)?.[0] ?? (errors || output));
  if (/ERR_MODULE_NOT_FOUND.*Cannot find package/.test(errors)) return { stopped: 'packages', detail };
  return { ...(!results.length && broken ? { stopped: 'import' } : { results }), broken, detail, errors };
}

/** Takes an import out of the test files of the checkout. Returns the names that went, for each file that had it. */
function dropImports(checkout, files, missing) {
  return (missing ? files : []).flatMap((path) => {
    const target = join(checkout.tree, path);
    const text = readFileSync(target, 'utf8');
    const kept = withoutImport(text, missing, target, checkout.tree);
    writeFileSync(target, kept.text);
    return kept.text === text ? [] : [{ target, names: kept.names }];
  });
}

/** Whether a test could tell that an import went from its file. One that a helper made is in no known place. */
function knows(checkout, files, dropped, key) {
  const [file, line, column] = JSON.parse(key);
  if (!files.some((path) => join(checkout.tree, path) === file)) return true;
  const names = dropped.filter(({ target }) => target === file).flatMap(({ names: gone }) => gone);
  return names.length > 0 && mentions(file, readFileSync(file, 'utf8'), names, line, column);
}

// Both runners return { results } with one entry for each test, or { stopped, detail } when no test could run.
// `start` makes the checkout anew and gives the environment, so that no run of tests sees what an earlier one left.
// With `narrow` they take the tests that need what is missing out of the checkout, and run the others. The Node runner
// then returns `missing`, and run again with that as `gone`, it takes the same out of the checkout before it starts.
// `last` is what stays of a fix in a last try, see `prove`.
const runners = {
  node: {
    select: (changes) => changes.filter(({ path, now }) => isNodeTest(path) && now !== null).map(({ path }) => path),
    async run(checkout, files, start, narrow, gone = []) {
      const first = start();
      for (const name of gone) dropImports(checkout, files, name);
      let result = await runFiles(checkout, files, first);
      let hidden;
      let dropped;
      const missing = [];
      for (let round = 0; narrow && result.broken && round < 5; round += 1) {
        missing.push(missingImport(result.errors));
        const env = start();
        const went = missing.map((name) => dropImports(checkout, files, name));
        if (!went.at(-1).length) break;
        dropped = went.flat();
        hidden ??= result.detail;
        result = await runFiles(checkout, files, env);
      }
      if (!hidden) return result;
      if (result.stopped) return { ...result, detail: hidden };
      return { hidden, kind: 'import', results: result.results.map((each) => ({ ...each, assertion: each.assertion && !knows(checkout, files, dropped, each.key) })), missing };
    },
  },
  rust: {
    last: ['files'],
    select: (changes) => changes.filter(({ path, now }) => isRust(path) && now !== null).flatMap(({ path, now, old }) => changedTests(path, lf(now), old ? lf(old) : '')),
    async run(checkout, names, start, narrow) {
      const env = start();
      const cargo = (args, limit) => run(process.execPath, [own('test-rust.mjs'), '--lib', '--offline', ...args], { cwd: checkout.tree, env, limit });
      let build = await cargo(['--no-run'], 25 * MINUTE);
      let hidden;
      // Each stage of the compiler can bring new errors, so this takes a few rounds at most.
      for (let round = 0; narrow && build.code > 0 && !build.timeout && round < 5; round += 1) {
        const left = dropBroken(checkout, names, buildErrors(build.output));
        if (!left.length) break;
        hidden ??= firstError(build.output);
        names = left;
        build = await cargo(['--no-run'], 25 * MINUTE);
      }
      if (build.timeout) throw new Error('cargo needed more than 25 minutes to build');
      if (build.code !== 0) {
        // Only an error in this crate says something about the commit. The rest is this machine.
        const detail = hidden ?? firstError(build.output);
        if (/^error: could not compile /m.test(build.output) && !/failed to run custom build command/.test(build.output)) return { stopped: 'compile', detail };
        throw new Error(`cargo could not build, which says nothing about the fix: ${detail}${/offline|download/.test(build.output) ? '. Run `cargo fetch --locked --manifest-path src-tauri/Cargo.toml` on that commit first' : ''}`);
      }
      const { output, timeout, code } = await cargo(['--', ...(names.includes(CRATE) ? [] : ['--exact', ...names])], 5 * MINUTE);
      if (timeout) return { stopped: 'timeout', detail: 'the run took longer than 5 minutes' };
      // The tests were built on the old code, so what they lack is ruled out, and a panic in the app or in a crate
      // it calls is the old code's own: many a fix here is for such a panic. Only a returned error is no proof.
      const results = readResults(output).map((result) => ({ ...result, assertion: result.should || Boolean(result.at) }));
      return code !== 0 && !results.some(({ result }) => result === 'failed') ? { stopped: 'died', detail: firstLine(output.match(/^error: test failed.*|^.*\(signal: .*$/m)?.[0] ?? output) } : { results, hidden, kind: 'compile' };
    },
  },
};

/**
 * What tests share, such as a helper or a sample, does not say which test uses it, so then all that may use it run.
 * That takes long, so the tests the commit changed come first.
 */
const kinds = [
  runners.node,
  {
    ...runners.node,
    select: (changes, prover) => (changes.some(({ path }) => path.startsWith('tests/') && !isNodeTest(path)) ? git(['ls-tree', '--full-tree', '--name-only', '-z', prover, 'tests/']).toString().split('\0').filter(isNodeTest) : []),
  },
  runners.rust,
  {
    ...runners.rust,
    select: (changes) => {
      const sharing = changes.filter(({ now }) => now !== null).flatMap(({ path, now, old, test }) => {
        if (isRust(path)) return sharingTests(path, lf(now), old ? lf(old) : '', test);
        return path.startsWith('src-tauri/') && isTest(path) ? [CRATE] : [];
      });
      const own = runners.rust.select(changes);
      return sharing.includes(CRATE) ? [CRATE] : sharing.some((name) => !own.includes(name)) ? [...new Set([...own, ...sharing])] : [];
    },
  },
];

const firstError = (output) => firstLine(output.match(/^error(?:\[E\d+\])?: .*$/m)?.[0] ?? output);

/** Takes the tests that do not build out of the checkout. Returns the names that are left, none when that is no help. */
function dropBroken(checkout, names, errors) {
  let left = names;
  const read = (path) => (existsSync(join(checkout.tree, path)) ? lf(readFileSync(join(checkout.tree, path))) : undefined);
  for (const [file, found] of Map.groupBy(errors, ({ path }) => path)) {
    const path = `src-tauri/${file}`;
    if (!isRust(path)) return [];
    const target = join(checkout.tree, path);
    const text = read(path);
    const kept = withoutBroken(path, text, found, isTestFile(path, read));
    if (kept === null) return [];
    const after = testFunctions(path, kept);
    const gone = [...testFunctions(path, text).keys()].filter((name) => !after.has(name));
    left = left.filter((name) => !gone.includes(name));
    writeFileSync(target, kept);
  }
  return errors.length ? left : [];
}

const STOPPED = {
  compile: (detail) => `the tests do not build: ${detail}`,
  import: (detail) => `a test file cannot be loaded: ${detail}`,
  timeout: (detail) => detail,
  died: (detail) => `the test program died: ${detail}`,
};
const ADVICE = {
  compile: 'The test uses something this fix added. Test through code that was there before: the command, worker or controller. Or commit the new helper or signature first as `refactor`, with the old behaviour, and the fix after it.',
  import: 'The test uses a file or an export this fix added. Test through code that was there before, or commit the new helper first as `refactor`, with the old behaviour, and the fix after it.',
  timeout: 'Give the wait in the test a limit of its own and assert on the result.',
  died: 'Make the test assert on the result.',
  skipped: 'A skipped test proves nothing. Make it run, or say in the reason where it was seen to fail.',
  none: 'Add a test that fails without the fix.',
  'not-run': 'If the test is for another system, say in the reason where it was seen to fail without the fix.',
  passes: 'The test does not reach the defect. Start it from the state that broke, through the code the app runs. If the fix acts on another system only, say in the reason where the test was seen to fail.',
  'new-only': 'So the test reaches only the new helper, and nothing shows that the app uses it. Test through code that was there before: the command, worker or controller.',
  broken: 'Make the tests of the commit pass first.',
  error: 'That is an accident or a missing function, not an assertion. Test through code that was there before. Where the old code throws and must not, assert that with `assert.doesNotThrow` or `assert.doesNotReject`. In Rust, `unwrap` what the test returns now.',
  covered: 'Take the fix out by hand and see the test fail, then say so in the reason.',
};

const no = (kind, reason) => ({ kind, reason });

/** What a run without the fix shows. `passed` holds the tests that pass with it. */
function judge(without, passed, keep) {
  if (without.stopped) {
    const kind = without.stopped === 'packages' ? 'import' : without.stopped;
    return no(kind, `without the fix, ${STOPPED[kind](without.detail)}`);
  }
  const failed = without.results.filter(({ key, result }) => result === 'failed' && passed.has(key));
  const red = failed.find(({ assertion }) => assertion);
  if (red) return { proven: true, test: red.name, message: `${firstLine(red.message)}${red.at ? ` (${red.at})` : ''}` };
  if (without.hidden) return no(without.kind, `some of its tests need something the fix added (${without.hidden}), and no other test fails on an assertion without it`);
  if (failed.length) return no(failed[0].timeout ? 'timeout' : 'error', `without the fix, "${failed[0].name}" fails: ${firstLine(failed[0].message)}`);
  if (without.broken) return no('import', `without the fix, ${STOPPED.import(without.detail)}`);
  if (keep === 'all') return no('new-only', 'its tests need something the fix added, and pass while the code that was there before is as it was');
  return no('passes', `its tests also pass without the fix (${without.results.length} run)`);
}

/** The tests that passed in a run. Two of one name in one place are told apart by nothing, so both must pass. */
function passing({ results = [] }) {
  const passed = new Set(results.filter(({ result }) => result === 'passed').map(({ key }) => key));
  for (const { key, result } of results) if (result !== 'passed') passed.delete(key);
  return passed;
}

/** Whether the tests that `prover` changed fail without the fix `sha`. */
async function prove(checkout, sha, prover) {
  const changes = readChanges(prover);
  const fix = readChanges(sha);
  const misses = [];
  for (const { select, run: runTests, last = [] } of kinds) {
    const tests = select(changes, prover);
    if (!tests.length) continue;
    const start = () => {
      checkout.fill(prover);
      return testEnvironment(checkout.root, checkout.home);
    };
    const kept = await runTests(checkout, tests, start);
    if (kept.stopped === 'packages') throw new Error(`${kept.detail}. Run \`pnpm install\` first`);
    if (kept.stopped) {
      misses.push(no('broken', `with the fix in place, ${STOPPED[kept.stopped](kept.detail)}`));
      continue;
    }
    const passed = passing(kept);
    if (!passed.size) {
      const failed = kept.results.find(({ result }) => result === 'failed');
      misses.push(failed ? no('broken', `with the fix in place, "${failed.name}" fails: ${firstLine(failed.message)}`)
        : kept.results.length ? no('skipped', 'each test it changed is skipped') : no('not-run', `none of the tests it changed runs on ${process.platform}`));
      continue;
    }
    // First everything goes back. When the tests then need what the fix added, new files and items stay, unused
    // by the old code, which tells a test of the app from one that only reaches the new helper. They also stay when
    // a red test may only miss a new file, which is no defect. New Rust items may lean on code that went back, so at
    // last those go as well.
    const addsFiles = shippedChanges(checkout.folder, fix).some(({ old }) => old === null);
    let miss;
    for (const keep of [undefined, 'all', ...last]) {
      const without = () => {
        const env = start();
        takeOut(checkout, shippedChanges(checkout.folder, fix, keep), prover);
        return env;
      };
      const ran = await runTests(checkout, tests, without, Boolean(keep));
      let result = judge(ran, passed, keep);
      // What a module did when it loaded went with its import. A test that fails for that fails with the fix in place as well.
      if (result.proven && ran.missing) result = judge(ran, passed.intersection(passing(await runTests(checkout, tests, start, false, ran.missing))), keep);
      if (result.proven && (keep || !addsFiles)) return result;
      if (result.proven) continue;
      // What still stands in the way with the new items in place says more than their absence.
      miss = keep === 'all' || !miss ? result : miss;
      if (!['compile', 'import'].includes(result.kind)) break;
    }
    misses.push(miss);
  }
  const miss = misses[0] ? { ...misses[0], reason: misses.map(({ reason }) => reason).join('; ') } : no('none', 'it changes no test');
  const packages = fix.find(changesPackages);
  if (!packages) return miss;
  return { unchecked: true, reason: `it changes ${packages.path}, and its tests ran with the packages installed here, never with the old ones (${miss.reason}). See the test fail with the old packages, then say where in the last paragraph: \`Fix-Proof: none, <reason>\`, or \`Fix-Proof-For: <sha> none, <reason>\` in a later commit` };
}

function proofFile(sha, prover) {
  const folder = join(resolve(git(['rev-parse', '--git-common-dir']).toString().trim()), 'sb-fix-proof');
  return join(folder, `${sha}${prover === sha ? '' : `-by-${prover}`}-${process.platform}-${VERSION}.json`);
}
function readProof(path) {
  try {
    const proof = JSON.parse(readFileSync(path, 'utf8'));
    return proof.proven === true ? proof : undefined;
  } catch (error) {
    if (error.code === 'ENOENT' || error instanceof SyntaxError) return undefined;
    throw error;
  }
}
function keepProof(path, proof) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(`${path}.${process.pid}`, `${JSON.stringify(proof)}\n`);
  renameSync(`${path}.${process.pid}`, path);
}

async function main() {
  const { values: options } = parseArgs({ options: { base: { type: 'string' }, head: { type: 'string' }, exceptions: { type: 'boolean' }, json: { type: 'boolean' } } });
  const head = commit(options.head ?? 'HEAD');
  const base = options.base ? commit(options.base) : git(['merge-base', 'origin/main', head]).toString().trim();
  const commits = readCommits(base, head);
  const fixes = commits.filter(({ subject }) => /^fix(?:\([^()]*\))?!?:/i.test(subject));
  const { said, notes } = readTrailers(commits, fixes);
  const exceptions = fixes.flatMap(({ sha, subject }) => (said.get(sha).excuse ? [{ sha, subject, ...said.get(sha).excuse }] : []));
  if (options.exceptions) {
    console.log(options.json ? JSON.stringify(exceptions) : exceptions.map(({ sha, subject, reason }) => `${short(sha)}  ${subject}\n           ${reason}`).join('\n') || 'No fix is excused.');
    return 0;
  }

  const root = git(['rev-parse', '--show-toplevel']).toString().trim();
  const id = createHash('sha256').update(resolve(git(['rev-parse', '--git-common-dir']).toString().trim())).digest('hex').slice(0, 8);
  const say = (line) => { if (!options.json) console.log(line); };
  const verdicts = [];
  let checkout;
  const work = () => (checkout ??= new Checkout(root, id));
  try {
    for (const { sha, subject } of fixes) {
      const { excuse, provers } = said.get(sha);
      const started = Date.now();
      const add = (verdict, more) => {
        verdicts.push({ sha, subject, verdict, ...more, seconds: Math.round((Date.now() - started) / 100) / 10 });
        say(`${verdict.padEnd(9)} ${short(sha)}  ${subject}\n${' '.repeat(21)}${more.reason ?? `"${more.test}" fails without it: ${more.message}`}${more.by ? ` (tests of ${short(more.by)})` : ''}`);
        if (more.kind) say(`${' '.repeat(21)}${ADVICE[more.kind]}`);
      };
      if (excuse) {
        add('excused', excuse);
        continue;
      }
      const tries = [...provers, sha].map((prover) => ({ prover, path: proofFile(sha, prover) }));
      const known = tries.map(({ prover, path }) => ({ prover, proof: readProof(path) })).find(({ proof }) => proof);
      if (known) {
        add('proven', { ...known.proof, cached: true, by: known.prover === sha ? undefined : known.prover });
        continue;
      }
      try {
        const changes = readChanges(sha);
        if (!changes.some(({ path }) => !isDocument(path)) || !shippedChanges(work().folder, changes).length) {
          add('nothing', { reason: 'it changes only tests or documents' });
          continue;
        }
      } catch (error) {
        // Such as a file that the guard's reader cannot follow, or a commit without a parent.
        if (!error.kind) {
          add('UNCHECKED', { reason: `could not check: ${error.message}` });
          continue;
        }
      }
      const misses = [];
      let proof;
      for (const { prover, path } of tries) {
        let result;
        try {
          result = await prove(work(), sha, prover);
        } catch (error) {
          if (wasInterrupted()) throw error;
          result = error.kind ? no(error.kind, error.message) : { unchecked: true, reason: `could not check: ${error.message}` };
        }
        // The folder is gone after the run, and its path says nothing.
        const plain = (text) => text.replaceAll(join(work().tree, sep), '');
        for (const key of ['reason', 'message']) if (result[key]) result[key] = plain(result[key]);
        if (result.proven) {
          keepProof(path, result);
          proof = { ...result, by: prover === sha ? undefined : prover };
          break;
        }
        misses.push({ ...result, reason: prover === sha ? result.reason : `tests of ${short(prover)}: ${result.reason}` });
      }
      if (proof) add('proven', proof);
      else if (misses.some(({ unchecked }) => unchecked)) add('UNCHECKED', { reason: misses.map(({ reason }) => reason).join('; ') });
      else add('UNPROVEN', { kind: misses[0].kind, reason: misses.map(({ reason }) => reason).join('; ') });
    }
  } finally {
    checkout?.remove();
  }
  const failed = verdicts.filter(({ verdict }) => verdict === 'UNPROVEN');
  const unchecked = verdicts.filter(({ verdict }) => verdict === 'UNCHECKED');
  if (options.json) console.log(JSON.stringify({ ok: !failed.length && !unchecked.length, base, head, platform: process.platform, commits: verdicts.map((entry) => ({ ...entry, verdict: entry.verdict.toLowerCase(), advice: ADVICE[entry.kind] })), exceptions, notes }));
  for (const note of notes) say(`note: ${note}`);
  if (failed.length) say(`\nfix-proof: ${failed.length} of ${fixes.length} fixes unproven. Where no test can show a fix, say why in its last paragraph: \`Fix-Proof: none, <reason>\`. Do not change a pushed commit. A later commit can carry \`Fix-Proof-For: <sha>\` when its tests prove the fix, or \`Fix-Proof-For: <sha> none, <reason>\`. Reviewers see every reason.`);
  else if (unchecked.length) say(`\nfix-proof: ${unchecked.length} of ${fixes.length} fixes could not be checked`);
  else say(`fix-proof: ${fixes.length ? `${fixes.length} fixes, each proven or excused` : 'no fix commits'} since ${short(base)}`);
  return failed.length ? 1 : unchecked.length ? 2 : 0;
}

try {
  process.exitCode = await main();
} catch (error) {
  console.error(`fix-proof: could not check: ${error.message}`);
  process.exitCode = 2;
}
