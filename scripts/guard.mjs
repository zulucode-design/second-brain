// Blocks the mistakes this project has already made, where a script can see them.
//
//   pnpm guard                      check HEAD and the working tree against the merge base with origin/main
//   pnpm guard --base <ref>         compare with another commit
//   pnpm guard --head <ref>         check that commit, without the working tree
//   pnpm guard --staged             check what the next commit would hold, without the working tree
//   pnpm guard --rules-from <ref>   use the rules of that commit instead, so a branch cannot weaken them
//   pnpm guard --exceptions         list the guard-allow comments this change adds
//   pnpm guard --guide [paths...]   print the known mistakes that matter for those files (default: the changed ones)
//   pnpm guard --form <id>          print one known mistake: its rule and what blocks it
//   --json                          print one JSON object, for scripts
//
// It stops honest mistakes that a script can see. It is no defence against an author who hides one on
// purpose: the review and the list of exceptions have to catch that.
// The rules read text, most of them one statement at a time, with its blocks of one expression and around its closures.
// A mistake that is spread over several statements passes unless the rule's own header names it. So does one in a branch
// of an `if` or a `match` used as a value, and one in a closure of several statements that another call runs. The review
// has to catch those too, and a mistake behind a call that the rule does not name.
//
// Exit code: 0 when nothing is new, 1 when something is, 2 when the check could not run.
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, relative } from 'node:path';
import { parseArgs } from 'node:util';
import { SAMPLES, loadRules, newExceptions, newHits, samples } from './guard/check.mjs';
import { FORMS, checkForms, describe, guide } from './guard/forms.mjs';
import { commit, git, readTrees } from './guard/tree.mjs';

function runRulesOf(ref, options) {
  const names = git(['ls-tree', '-r', '-z', '--full-tree', '--name-only', commit(ref), 'scripts/guard.mjs', 'scripts/guard/', `${SAMPLES}/`]).toString().split('\0').filter(Boolean);
  if (!names.includes('scripts/guard.mjs')) {
    console.log(`guard: ${ref} has no rules yet, so there is nothing to run`);
    return 0;
  }
  const folder = mkdtempSync(join(tmpdir(), 'second-brain-guard-'));
  try {
    for (const name of names) {
      mkdirSync(dirname(join(folder, name)), { recursive: true });
      writeFileSync(join(folder, name), git(['show', `${ref}:${name}`]));
    }
    const pass = [...['base', 'head'].flatMap((name) => (options[name] ? [`--${name}`, options[name]] : [])), ...['staged', 'json'].flatMap((name) => (options[name] ? [`--${name}`] : []))];
    return spawnSync(process.execPath, [join(folder, 'scripts/guard.mjs'), ...pass], { stdio: 'inherit' }).status ?? 2;
  } finally {
    rmSync(folder, { recursive: true, force: true });
  }
}

const mergeBase = (heads) => git(['merge-base', 'origin/main', ...heads]).toString().trim();
/** The commits that are being merged into HEAD, if any: what they bring is not this branch's own change. */
const merging = () => {
  const path = git(['rev-parse', '--git-path', 'MERGE_HEAD']).toString().trim();
  return existsSync(path) ? readFileSync(path, 'utf8').split('\n').filter(Boolean) : [];
};

/** The list of known mistakes as each commit after `base` left it, on the way to any of `tips`. */
const pastLists = (base, tips) => git(['log', '--format=%H', '--full-history', ...tips, `^${base}`, '--', `:/${FORMS}`]).toString().split('\n')
  .filter((sha) => sha && git(['ls-tree', '--full-tree', sha, FORMS]).length).map((sha) => git(['show', `${sha}:${FORMS}`]).toString());

async function run() {
  const { values: options, positionals } = parseArgs({
    allowPositionals: true,
    options: { base: { type: 'string' }, head: { type: 'string' }, staged: { type: 'boolean' }, 'rules-from': { type: 'string' }, exceptions: { type: 'boolean' }, guide: { type: 'boolean' }, form: { type: 'string' }, json: { type: 'boolean' } },
  });
  if (options['rules-from']) return runRulesOf(options['rules-from'], options);
  if (positionals.length && !options.guide) throw new Error(`unexpected argument: ${positionals[0]}`);
  if (options.staged && options.head) throw new Error('--staged and --head name two different things to check');
  // The commit hook gets the index of that commit from git, so the tree is the one the commit will hold.
  const head = options.staged ? git(['write-tree']).toString().trim() : options.head && commit(options.head);
  const tips = options.head ? [head] : ['HEAD', ...merging()];
  const base = options.base ? commit(options.base) : mergeBase(tips);
  const { files, base: before, changed, paths: all } = readTrees(base, head);

  if (options.form) {
    console.log(describe(files, options.form));
    return 0;
  }
  if (options.guide) {
    const root = git(['rev-parse', '--show-toplevel']).toString().trim();
    const paths = positionals.map((path) => relative(root, path).replaceAll('\\', '/'));
    console.log(guide(files, paths.length ? paths : changed));
    return 0;
  }
  const exceptions = newExceptions(files, before);
  if (options.exceptions) {
    console.log(options.json ? JSON.stringify(exceptions) : exceptions.map(({ path, line, rule, reason }) => `${path}:${line}  ${rule}: ${reason}`).join('\n') || 'No new exceptions.');
    return 0;
  }

  if (![...files.keys()].some((path) => path.startsWith('src'))) throw new Error('no source file was read');
  const rules = await loadRules();
  const bare = rules.filter(({ id }) => ['bad', 'good'].some((kind) => !samples(id).some(({ name }) => name.startsWith(kind))));
  if (!rules.length || bare.length) throw new Error(`rules without a bad and a good sample: ${bare.map(({ id }) => id).join(', ') || 'no rules found'}`);

  const found = rules.map((rule) => ({ rule, hits: newHits(rule, files, before) })).filter(({ hits }) => hits.length);
  const problems = found.filter(({ rule }) => !rule.warning);
  const forms = checkForms(files, before, all, pastLists(base, tips));
  const failed = problems.length > 0 || forms.length > 0;
  if (options.json) {
    const list = (groups) => groups.flatMap(({ rule, hits }) => hits.map((hit) => ({ ...hit, forms: rule.forms, say: rule.say })));
    console.log(JSON.stringify({ ok: !failed, base, head: head ?? commit('HEAD'), problems: list(problems), warnings: list(found.filter(({ rule }) => rule.warning)), forms, exceptions }));
    return failed ? 1 : 0;
  }
  for (const { rule, hits } of found) {
    console.log(`\n${rule.warning ? 'warning' : 'NEW'}  ${rule.id}  (${rule.forms.join(', ')})`);
    for (const { path, line, text } of hits) console.log(`  ${path}:${line}  ${text.length > 160 ? `${text.slice(0, 157)}...` : text}`);
    console.log(`  ${rule.say}`);
  }
  if (forms.length) console.log(`\nThe list of known mistakes:\n${forms.map((problem) => `  ${problem}`).join('\n')}`);
  console.log(failed
    ? '\nguard: failed. Where a hit is right as it stands, say so on the line above it: `// guard-allow <rule>: <reason>`. Reviewers see every one. A Rust file that only tests use must begin with `#![cfg(test)]`, and Clippy refuses a second one before its `mod` line.'
    : `guard: nothing new against ${base.slice(0, 9)} (${rules.length} rules, ${files.size} files)`);
  return failed ? 1 : 0;
}

try {
  process.exitCode = await run();
} catch (error) {
  console.error(`guard: could not check: ${error.message}`);
  process.exitCode = 2;
}
