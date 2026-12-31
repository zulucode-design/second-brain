import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { loadRules, newExceptions, newHits } from '../scripts/guard/check.mjs';
import { checkForms, describe, guide } from '../scripts/guard/forms.mjs';

const repo = fileURLToPath(new URL('../', import.meta.url));
const tree = (files) => new Map(Object.entries(files));
const rules = new Map((await loadRules()).map((rule) => [rule.id, rule]));
const found = (rule, now, before) => newHits(rules.get(rule), tree(now), tree(before)).map(({ path, line }) => `${path}:${line}`);

const A = 'src-tauri/src/a.rs';
const B = 'src-tauri/src/b.rs';
const write = 'fn save(path: &Path) {\n    fs::write(path, "x").unwrap();\n}\n';

test('an old hit passes, also when it moved to another file', () => {
  assert.deepEqual(found('raw-write', { [A]: write }, { [A]: write }), []);
  assert.deepEqual(found('raw-write', { [B]: `\n${write}` }, { [A]: write }), []);
});

test('a copied hit is new', () => {
  assert.deepEqual(found('raw-write', { [A]: write, [B]: write }, { [A]: write }), [`${B}:2`]);
  assert.equal(found('raw-write', { [A]: write + write }, { [A]: write }).length, 1);
});

// One statement per rule that reads statements, with its detail left open.
const STATEMENTS = {
  'raw-write': [A, 'fn', (x) => `fs::write(${x}, "x")?;`],
  'dropped-error': [A, 'fn', (x) => `let _ = save_config(${x});`],
  'http-client': [A, 'fn', (x) => `let client = Client::builder().timeout(${x}).build()?;`],
  'walk-errors-dropped': [A, 'fn', (x) => `let all = read_dir(${x})?.flatten();`],
  'read-becomes-default': [A, 'fn', (x) => `let text = read_to_string(${x}).unwrap_or_default();`],
  'assign-awaited': ['scripts/a.mjs', 'function', (x) => `failure ??= await stop(${x});`],
  'editor-update-flag': ['src/a.ts', 'function', (x) => `editor.commands.setContent(${x});`],
  'fixed-sleep': ['tests/a.test.mjs', 'function', (x) => `await sleep(500 + ${x.length});`],
};
for (const [rule, [path, fn, statement]] of Object.entries(STATEMENTS)) {
  const other = path.replace(/a\./, 'b.');
  const body = (name, ...lines) => `${fn} ${name}() {\n  start();\n  ${lines.join('\n  ')}\n  finish();\n}\n`;
  const count = (now, before) => found(rule, now, before).length;

  test(`${rule}: an old hit excuses itself, moved or edited, and nothing else`, () => {
    const old = { [path]: body('scratch', statement('scratch')) };
    assert.equal(count(old, {}), 1);
    assert.equal(count({ [other]: `\n\n${old[path]}` }, old), 0, 'the function moved');
    assert.equal(count({ [path]: body('temporary', 'more();', statement('scratch')) }, old), 0, 'the function got another name');
    assert.equal(count({ [path]: body('scratch', statement('folder')) }, old), 0, 'edited where it stood');
    assert.equal(count({ [path]: body('scratch', statement('scratch'), 'more();') }, old), 0, 'something new beside it');
    // The line beside it can be the old statement repaired, and nothing tells.
    const repaired = 'repaired(scratch);';
    for (const now of [[repaired, statement('note')], [statement('note'), repaired], [`${repaired} ${statement('note')}`], [`${statement('note')} ${repaired}`]]) {
      assert.equal(count({ [path]: body('scratch', ...now) }, old), 1, `the old one repaired, and a new one: ${now}`);
      const alone = (text) => ({ [path]: `${fn} scratch() {\n  ${text}\n}\n` });
      assert.equal(count(alone(now.join('\n  ')), alone(statement('scratch'))), 1, `with no other line: ${now}`);
    }
    if (fn === 'function') {
      const bare = (...lines) => ({ [path]: body('scratch', ...lines).replaceAll(';', '') });
      // That rule reads from the last semicolon, so it reports the edit too, which hides nothing.
      assert.equal(count(bare(statement('folder')), bare(statement('scratch'))), Number(rule === 'assign-awaited'), 'edited, without semicolons');
      assert.equal(count(bare(repaired, statement('note')), bare(statement('scratch'))), 1, 'repaired, and a new one, without semicolons');
    }
    const spread = (text) => text.replace(/\((?!\))/, '(\n    ').replace(/\)(?=[^)]*$)/, ',\n  )');
    assert.equal(count({ [path]: body('scratch', spread(statement('folder'))) }, { [path]: body('scratch', spread(statement('scratch'))) }), 0, 'edited over more lines');
    assert.equal(count({ [path]: body('scratch', repaired, spread(statement('note'))) }, { [path]: body('scratch', spread(statement('scratch'))) }), 1, 'repaired, and a new one over more lines');
    assert.equal(count({ [path]: body('scratch', statement('scratch'), statement('note')) }, old), 1, 'a second one beside it');
    assert.equal(count({ [path]: body('save_note', 'more();', statement('note')) }, old), 1, 'another function took its place');
    assert.equal(count({ [path]: body('scratch'), [other]: body('save_note', statement('scratch')) }, old), 1, 'the same words in a function of another file');
    assert.equal(count({ [path]: body('save_note', 'read();', 'check();', 'sign();', statement('scratch')) }, old), 1, 'the same words in a function that does something else');
    const long = (...lines) => ({ [path]: body('scratch', ...lines) });
    assert.equal(count(long('one();', 'two();', statement('note')), long(statement('scratch'), 'one();', 'two();')), 1, 'another statement of the same function');
  });
}

test('a hit outside any function is known by what it declares', () => {
  const top = (name, more = '') => ({ [A]: `use a;\nstatic ${name}: Lazy<Client> = Lazy::new(|| Client::new(${more}));\n` });
  assert.deepEqual(found('http-client', top('LOCAL', 'x'), top('LOCAL')), []);
  assert.deepEqual(found('http-client', { [B]: top('LOCAL')[A] }, top('LOCAL')), []);
  assert.equal(found('http-client', top('REMOTE'), top('LOCAL')).length, 1);
  const script = (...lines) => ({ 'scripts/a.mjs': lines.join('\n') });
  assert.deepEqual(found('assign-awaited', script('one();', 'failure ??= await stop(b);'), script('one();', 'failure ??= await stop(a);')), []);
  assert.equal(found('assign-awaited', script('one();', 'failure ??= await stop(b);'), script('failure ??= await stop(a);', 'one();')).length, 1);
});

test('a lint switched off for one function is not switched off for another', () => {
  const off = (name) => `#[allow(clippy::disallowed_methods)]\nfn ${name}() {\n    a();\n}\n`;
  assert.deepEqual(found('weakened-guard', { [B]: off('scratch') }, { [A]: off('scratch') }), []);
  assert.equal(found('weakened-guard', { [A]: off('save_note').replace('a()', 'b()') }, { [A]: off('scratch') }).length, 1);
});

const STATE = { 'src-tauri/src/state.rs': 'pub struct AppState {\n    pub config: Mutex<C>,\n    pub semantic_index: Mutex<S>,\n}\n' };
const inverted = (name, extra = '') => `fn ${name}(state: &AppState) {\n${extra}    let slot = state.semantic_index.lock();\n    let config = state.config.lock();\n}\n`;

test('a lock pair is known by its function, so other edits and moves leave it old', () => {
  const locks = (now, before) => found('lock-order', { ...STATE, ...now }, { ...STATE, ...before });
  assert.deepEqual(locks({ [B]: inverted('open', '    log();\n') }, { [A]: inverted('open') }), []);
  assert.deepEqual(locks({ [A]: inverted('open') + inverted('rename') }, { [A]: inverted('open') }), [`${A}:7`]);
  // Functions that share a name are told apart by their file and their type.
  assert.deepEqual(locks({ [A]: inverted('open'), [B]: inverted('open') }, { [A]: inverted('open') }), [`${B}:3`]);
  const typed = (type) => `impl ${type} {\n${inverted('open')}}\n`;
  assert.deepEqual(locks({ [A]: typed('Vault') + typed('Index') }, { [A]: typed('Vault') }), [`${A}:10`]);
  assert.equal(locks({ [A]: typed('Vault').replace(/ {4}let slot.*\n/, '') + typed('Index') }, { [A]: typed('Vault') }).length, 1, 'the old one was repaired');
  assert.equal(locks({ [A]: 'fn open() {}\n', [B]: inverted('open') }, { [A]: inverted('open') }).length, 1, 'the old one was repaired, not moved');
  assert.deepEqual(locks({ [A]: typed('Index') }, { [A]: typed('Vault') }), [], 'the type got another name');
  assert.deepEqual(locks({ [A]: inverted('open').replace('}\n', '    drop(config);\n    let again = state.config.lock();\n}\n') }, { [A]: inverted('open') }), [`${A}:5`], 'a second time in one function');
});

test('a comment in AppState hides no lock', () => {
  const state = { 'src-tauri/src/state.rs': STATE['src-tauri/src/state.rs'].replace('    pub semantic', '    /// Not held with `}` around it.\n    // pub old: Mutex<O>,\n    pub semantic') };
  assert.equal(found('lock-order', { ...state, [A]: inverted('open') }, state).length, 1);
});

test('a command is known by its file too', () => {
  const command = (name) => `#[tauri::command]\nfn ${name}(path: String) {\n    open(path)\n}\n`;
  assert.deepEqual(found('confined-paths', { [B]: command('read') }, { [A]: command('read') }), []);
  assert.equal(found('confined-paths', { [A]: command('read'), [B]: command('read') }, { [A]: command('read') }).length, 1);
});

test('a call runs the function its file means, not one that shares the name', () => {
  const lock = '    let config = state.config.lock();\n';
  const callee = (body) => `pub fn load(state: &AppState) {\n${body}}\n`;
  const caller = (line, use = '') => `${use}fn open(state: &AppState) {\n    let slot = state.semantic_index.lock();\n    ${line}\n}\n`;
  const hits = (text, one = lock, two = '') => found('lock-order', { ...STATE, 'src-tauri/src/one.rs': callee(one), 'src-tauri/src/two.rs': callee(two), [A]: text }, STATE).length;
  assert.equal(hits(caller('load(state);', 'use crate::one::load;\n')), 1);
  assert.equal(hits(caller('load(state);', 'use crate::two::load;\n')), 0);
  assert.equal(hits(caller('load(state);', 'use crate::{one::{keep, load}, two};\n')), 1);
  assert.equal(hits(caller('read(state);', 'use crate::one::load as read;\n')), 1);
  assert.equal(hits(caller('one::load(state);')), 1);
  assert.equal(hits(caller('two::load(state);')), 0);
  // Two types that share a name in two files, and a call that could run either function.
  const typed = (body) => `impl Index {\n    fn load(&self, state: &AppState) {\n${body}}\n    fn open(&self, state: &AppState) {\n        let slot = state.semantic_index.lock();\n        self.load(state);\n    }\n}\n`;
  assert.deepEqual(found('lock-order', { ...STATE, [A]: typed(lock), [B]: typed('') }, STATE), [`${A}:7`]);
  const command = '#[tauri::command]\nfn read(note: &Note, path: String) {\n    note.check(path)\n}\n';
  const checks = (body) => `impl X {\n    fn check(&self, path: String) {\n        ${body}\n    }\n}\n`;
  assert.equal(found('confined-paths', { [A]: command, [B]: checks('ensure_note_path(path)') }, {}).length, 0);
  assert.equal(found('confined-paths', { [A]: command, [B]: checks('ensure_note_path(path)'), 'src-tauri/src/c.rs': checks('open(path)').replace('X', 'Y') }, {}).length, 1);
});

test('a field that only test builds have hides nothing after it', () => {
  const state = '#[derive(Default)]\npub struct State {\n    #[cfg(test)]\n    scans: AtomicUsize,\n    #[cfg(test)]\n    pub(crate) events: Vec<u8>\n}\n';
  assert.deepEqual(found('raw-write', { [A]: state + write }, {}), [`${A}:9`]);
  const made = 'fn make() -> State {\n    State {\n        #[cfg(test)]\n        scans: AtomicUsize::new(0),\n    }\n}\n';
  assert.deepEqual(found('raw-write', { [A]: made + write }, {}), [`${A}:8`]);
  assert.deepEqual(found('raw-write', { [A]: `#[cfg(test)]\npub(crate) fn helper<A, B>(a: A, b: B) {\n    fs::write("a", "x").unwrap();\n}\n` }, {}), []);
});

test('guard-allow on the line above excuses a hit, for its own rule and with a reason', () => {
  const allowed = (comment) => ({ [A]: `fn save(path: &Path) {\n    ${comment}\n    fs::write(path, "x").unwrap();\n}\n` });
  assert.deepEqual(found('raw-write', allowed('// guard-allow raw-write: the file is new and private to this run'), {}), []);
  assert.equal(found('raw-write', allowed('// guard-allow raw-write:'), {}).length, 1);
  assert.equal(found('raw-write', allowed('// guard-allow lock-order: wrong rule'), {}).length, 1);
  // Taking the comment away makes the old hit new.
  assert.equal(found('raw-write', { [A]: write }, allowed('// guard-allow raw-write: a reason')).length, 1);
});

test('an exception is new when its file or the line it excuses is', () => {
  const excuse = (line) => `// guard-allow raw-write: a reason\n${line}\n`;
  const old = tree({ [A]: excuse('one();') });
  assert.deepEqual(newExceptions(tree({ [A]: `\n${excuse('  one();')}` }), old), []);
  assert.deepEqual(newExceptions(tree({ [A]: excuse('two();') }), old), [{ path: A, line: 1, rule: 'raw-write', reason: 'a reason' }]);
  assert.equal(newExceptions(tree({ [A]: excuse('one();') + excuse('one();') }), old).length, 1);
  assert.equal(newExceptions(tree({ [B]: excuse('one();') }), old).length, 1);
});

test('a rule on syntax sees no text, and text hides no code from it', () => {
  const at = (path, lines) => found('editor-update-flag', { [path]: lines.join('\n') }, {}).map((hit) => Number(hit.split(':')[1]));
  assert.deepEqual(at('src/a.ts', [
    'e.setContent(`<p>${name}, :) hello</p>`);',
    "e.setContent(')', { emitUpdate: false });",
    "const text = 'it\\'s e.setContent(html)' + \"e.setContent(html)\"; // e.setContent(html)",
    'const both = `e.setContent(html) ${e.setContent(html)} ${`${`}`} e.setContent(html)`}`;',
    "const pattern = /[/'\"`]e.setContent\\(html\\)/g; e.setContent(html);",
    "const half = (a + b) / 2; const url = 'https://x'; e.setContent(html); const third = n++ / 3;",
    "const open = 'src/**'; e.setContent(html); /* e.setContent(html)",
    "e.setContent(html) don't */ e.setContent(html);",
    'if (x) return /`/.test(y); e.setContent(html);',
  ]), [1, 4, 5, 6, 7, 8, 9]);
  assert.deepEqual(at('src/A.svelte', [
    '<script lang="ts">',
    "  const tag = '<p>'; e.setContent(html);",
    '</script>',
    "<p title=\"e.setContent(html)\">It's e.setContent(html)</p> <!-- { e.setContent(html) -->",
    "{#if it}<button class=\"a {b}\" onclick={() => e.setContent(html)}>Don't</button>{:else if /`/.test(it)}`{/if}",
    '<style>p::after { content: "e.setContent(html)"; }</style>',
    '{@html e.setContent(html)}',
  ]), [2, 5, 7]);
});

test('a field, an argument or a statement for tests only hides nothing after it', () => {
  const after = (text) => found('raw-write', { [A]: `${text}\n${write}` }, {}).length;
  for (const text of [
    'struct A {\n    #[cfg(test)]\n    hook: Option<Box<dyn Fn() + Send>>,\n}',
    'fn a() {\n    A {\n        #[cfg(test)]\n        hook: None,\n    };\n}',
    'fn a() -> bool {\n    #[cfg(test)]\n    if tests::FAIL.with(|fail| fail.get()) {\n        return false;\n    }\n    true\n}',
    'enum A {\n    B,\n    #[cfg(test)]\n    C\n}',
    '#[cfg(test)]\nuse a::{b, c};',
    '#[cfg(test)]\nfn a<A, B>(a: A) -> Result<A, B> where A: C {\n    b()\n}',
    '#[cfg(test)]\npub(crate) const NAME: &str = "x";',
  ]) {
    assert.equal(after(text), 1, text);
  }
  assert.equal(after(`#[cfg(test)]\npub(crate) mod tests {\n    ${write}}`), 1);
  assert.equal(after(`#[cfg(test)]\nimpl<A, B> C<A, B> for D {\n    ${write}}`), 1);
});

test('a rule that lost what it reads says so', () => {
  const state = { ...STATE, [A]: 'fn a() {}\n' };
  const renamed = { ...state, 'src-tauri/src/state.rs': STATE['src-tauri/src/state.rs'].replace('AppState', 'Shared') };
  assert.throws(() => found('lock-order', renamed, state), /no lock of AppState/);
  assert.throws(() => found('lock-order', { [A]: 'fn b() {}\n' }, state), /no lock of AppState/);
  const hidden = { ...state, 'src-tauri/src/state.rs': STATE['src-tauri/src/state.rs'].replace('Mutex<C>', 'SharedConfig') };
  assert.match(found('lock-order', hidden, state).join(), /state\.rs:2/);
  const long = { ...state, 'src-tauri/src/state.rs': STATE['src-tauri/src/state.rs'].replace('config: Mutex<C>', 'config:\n        Mutex<\n            C,\n        >') };
  assert.deepEqual(found('lock-order', long, state), []);
  const conf = { 'src-tauri/tauri.conf.json': '{"app":{"windows":[{"label":"main"}]}}' };
  assert.throws(() => found('windows-declared', { 'src-tauri/tauri.conf.json5': '{}' , 'src-tauri/tauri.linux.conf.json': '{}' }, conf), /tauri\.conf\.json/);
  // Rust outside src-tauri/src is read too, except the build script.
  assert.equal(found('raw-write', { 'crates/a/src/lib.rs': write }, {}).length, 1);
  assert.equal(found('raw-write', { 'src-tauri/build.rs': write }, {}).length, 0);
  assert.equal(found('editor-update-flag', { 'src/a.js': 'e.setContent(html);' }, {}).length, 1);
  // Neither its name nor a module elsewhere makes a file a test. It says so itself, as the compiler reads it.
  const tests = { [A]: '#[cfg(test)]\nmod tests;' };
  for (const path of ['src-tauri/src/b/tests.rs', 'src-tauri/src/test.rs', 'crates/a/src/tests.rs', 'crates/a/tests/all.rs']) {
    assert.equal(found('raw-write', { ...tests, [path]: write }, {}).length, 1, path);
    assert.equal(found('raw-write', { ...tests, [path]: `//! Notes.\n#![allow(dead_code)]\n#![cfg(test)]\n${write}` }, {}).length, 0, path);
  }
  for (const start of ['// #![cfg(test)]', '#![cfg(any(test, unix))]', '#[cfg(test)]\nuse a::b;', 'fn a() {}\n#![cfg(test)]']) assert.equal(found('raw-write', { [B]: `${start}\n${write}` }, {}).length, 1, start);
});

const FORMS = 'docs/agents/defects/forms.json';
const form = (id, more = {}) => ({ id, title: `Title of ${id}`, rule: 'Do the right thing.', signs: '', globs: ['src**'], helper: '', count: 2, p1: 0, block: { state: 'part', by: ['test:tests/a.test.mjs > it holds'], left: 'x' }, ...more });
const listed = (forms, files = {}) => tree({
  [FORMS]: JSON.stringify({ kinds: [{ id: 'race' }], forms }),
  'docs/agents/defect-checklist.md': 'Read this first.',
  'tests/a.test.mjs': "test('it holds', () => {});\ntest(`${system}: it ends`, () => {});\ntest('it holds in the end', () => {});\ntest(\"before it holds\", () => {});\ntest('Linux: it holds', () => {});\ntest('Windows: it holds', () => {});\ntest('it doesn\\'t (yet)', () => {});\n// it is only named 'here'\n// test('it holds', () => {});\n/* test('it is off', () => {}); */\nconst fixture = \"test('it holds', () => {})\" + `it('it holds')`;\ntest('it is there twice', () => {});\ntest('it is there twice', { skip: true }, () => {});",
  '.github/workflows/verify.yml': 'jobs:\n  guards:\n    runs-on: x\n',
  [A]: '#[cfg(test)]\nmod tests {\n    #[test]\n    fn it_is_kept() {}\n    // fn it_is_off() {}\n}\n',
  ...files,
});
const block = (state, by, left = 'x') => ({ block: { state, by, left } });
const problems = (forms, before = [], files) => checkForms(listed(forms, files), before ? listed(before) : tree({}));

test('the list may grow, and nothing in it may be lost', () => {
  const two = [form('race/a', { count: 5, p1: 1 }), form('race/b')];
  assert.deepEqual(problems([...two, form('race/c')], two), []);
  assert.match(problems([two[0]], two).join(), /race\/b is gone/);
  assert.match(problems([{ ...two[0], count: 4 }, two[1]], two).join(), /count fell from 5 to 4/);
  assert.match(problems([{ ...two[0], p1: 0 }, two[1]], two).join(), /p1 fell/);
  assert.deepEqual(problems([two[0], { ...two[1], merged_into: 'race/a' }], two), []);
  // Every chain of merged forms ends at one that stands, or a rule would leave the guide.
  const chain = (...targets) => problems(targets.map((merged_into, index) => form(`race/${'abcd'[index]}`, merged_into === undefined ? {} : { merged_into })));
  assert.deepEqual(chain('race/b', 'race/c', undefined, 'race/a'), []);
  for (const targets of [['race/a'], ['race/b', 'race/a'], ['race/b', 'race/c', 'race/a'], ['race/z'], ['race/b', 'race/z'], ['race/b', ''], ['race/b', null], [null]]) {
    assert.equal(chain(...targets).length, targets.length, targets.join());
    assert.match(chain(...targets).join(), /leads to no form that still stands/, targets.join());
    assert.equal(chain(...targets, undefined).length, targets.length, 'a form that stands elsewhere does not help');
  }
  assert.match(problems([form('race/a', { globs: [] })]).join(), /no guide shows it/);
  assert.match(problems([two[1], two[1]]).join(), /listed twice/);
  assert.match(checkForms(tree({}), listed(two)).join(), /missing/);
});

test('what a commit of the branch added to the list stays too', (t) => {
  const { git, put, commit, guard } = makeRepository(t);
  const list = JSON.parse(git('show', `HEAD:${FORMS}`));
  const save = ({ kinds = [], forms = [] }) => put(FORMS, JSON.stringify({ kinds: [...list.kinds, ...kinds], forms: [...list.forms, ...forms] }));
  const added = { kinds: [{ id: 'new-kind' }], forms: [form('new-kind/a', { count: 5, ...block('none', ['gate:review']) })] };
  save(added);
  commit('add');
  const says = (args, expected) => {
    const { status, stdout, stderr } = guard(...args);
    assert.equal(status, expected ? 1 : 0, stdout + stderr);
    if (expected) assert.match(stdout, expected);
  };
  says([]);
  save({ kinds: added.kinds });
  says([], /new-kind\/a is gone/);
  git('add', '-A');
  says(['--staged'], /new-kind\/a is gone/);
  save({ kinds: added.kinds, forms: [{ ...added.forms[0], count: 4 }] });
  says([], /count fell from 5 to 4/);
  save({});
  // Also when it is committed, and more came after it.
  const removed = commit('remove');
  put('docs/a.md', 'x');
  commit('more');
  says([], /the kind new-kind is gone/);
  says(['--head', removed], /new-kind\/a is gone/);
  rmSync(join(git('rev-parse', '--show-toplevel'), FORMS));
  says([], /forms\.json is missing/);
});

test('what a merge brings to the list stays too, before it is committed', (t) => {
  const { git, put, commit, base, guard } = makeRepository(t);
  const list = JSON.parse(git('show', `HEAD:${FORMS}`));
  // More than one branch can be merged in one commit.
  const names = ['one', 'two'];
  for (const name of names) {
    git('checkout', '-qb', name, base);
    put('docs/' + name, 'x');
    const added = { kinds: [{ id: 'new-kind' }], forms: [form(`new-kind/${name}`, block('none', ['gate:review']))] };
    if (name === 'two') put(FORMS, JSON.stringify({ kinds: [...list.kinds, ...added.kinds], forms: [...list.forms, ...added.forms] }));
    commit(name);
  }
  git('checkout', '-qb', 'mine', base);
  put('docs/mine', 'x');
  commit('mine');
  git('merge', '-q', '--no-commit', '--no-ff', ...names);
  assert.equal(guard().status, 0, guard().stdout);
  put(FORMS, JSON.stringify(list));
  git('add', '-A');
  for (const args of [[], ['--staged']]) {
    const { status, stdout } = guard(...args);
    assert.equal(status, 1);
    assert.match(stdout, /the kind new-kind is gone[^]*new-kind\/two is gone/);
  }
});

test('a form must show in the guide', () => {
  const lost = (more, paths) => checkForms(listed([form('race/a', more)]), tree({}), paths).join();
  for (const more of [{ title: '' }, { rule: '' }, { globs: [] }]) assert.match(lost(more), /it needs a title, a rule and the files/);
  assert.equal(lost({ globs: ['src/lib/**'] }, ['src/lib/a.ts']), '');
  assert.match(lost({ globs: ['src/lib/**'] }, ['src/library/a.ts']), /no file fits src\/lib\/\*\*/);
});

test('a block must exist', () => {
  // That a test runs and passes is for scripts/verify.mjs to see.
  for (const by of ['test:tests/a.test.mjs > it holds', 'test:tests/a.test.mjs > a group > linux: it ends', 'test:tests/a.test.mjs > before it holds', 'test:tests/a.test.mjs > Linux: it holds', "test:tests/a.test.mjs > it doesn't (yet)", 'test:a::tests::it_is_kept', 'test@windows:a::tests::it_is_kept', 'ci:guards', 'issue:#294']) assert.deepEqual(problems([form('race/a', block('part', [by]))]), [], by);
  for (const by of ['test:tests/a.test.mjs > it was', 'test@windows:a::tests::it_was', 'test@macos:tests/a.test.mjs > it holds', 'test:it holds', 'test:tests/a.test.mjs > it is there twice', 'test:a.test.mjs > it holds', 'test:tests/a.test.mjs > here', 'test:tests/a.test.mjs > it is off', 'test:tests/a.test.mjs > : it ends', 'test:tests/a.test.mjs > macOS: it holds', 'test:tests/b.test.mjs > it holds', 'test:it_is_kept', 'test:tests::it_is_kept', 'test:b::tests::it_is_kept', 'test:a::it::it_is_kept', 'test:a::tests::it_is', 'test:a::tests::it_is_off', 'ci:verify', 'clippy:std::fs::write', 'issue:294', 'guard:raw-write', 'hope:x', 'gate:hope']) {
    assert.match(problems([form('race/a', block('part', [by]))]).join(), /does not exist/, by);
  }
  const clippy = (text) => problems([form('race/a', block('part', ['clippy:std::fs::write']))], [], { 'src-tauri/clippy.toml': text }).length;
  assert.equal(clippy('disallowed-methods = [{ reason = "see #294", path = "std::fs::write" }]'), 0);
  assert.equal(clippy('disallowed-methods = [ # "std::fs::write",\n]'), 1);
});

test('a rule and the list name each other', () => {
  const rule = (more = '') => ({ 'scripts/guard/rules/raw.mjs': `export default {\n  ${more}forms: ['race/a'],\n};` });
  assert.deepEqual(problems([form('race/a', block('part', ['guard:raw']))], [], rule()), []);
  assert.match(problems([form('race/a')], [], rule()).join(), /does not name guard:raw/);
  assert.match(problems([form('race/a', block('part', ['guard:raw'])), form('race/b', block('part', ['guard:raw']))], [], rule()).join(), /race\/b: "guard:raw" does not list this form/);
  // A rule that only warns blocks nothing.
  assert.match(problems([form('race/a', block('part', ['guard:raw']))], [], rule('warning: true,\n  ')).join(), /does not exist/);
});

test('an unblocked form says what is left and names a gate, and one with a P1 fault needs more', () => {
  assert.deepEqual(problems([form('race/a', block('none', ['gate:evidence']))]), []);
  assert.match(problems([form('race/a', block('none', []))]).join(), /name a gate/);
  assert.match(problems([form('race/a', block('none', ['gate:evidence'], ''))]).join(), /what is left/);
  assert.match(problems([form('race/a', { p1: 1, ...block('none', ['gate:evidence']) })]).join(), /P1 fault/);
  assert.match(problems([form('race/a', block('part', ['gate:evidence']))]).join(), /names no block/);
});

test('the guide stays short', () => {
  assert.match(problems([], [], { 'docs/agents/defect-checklist.md': 'word '.repeat(701) }).join(), /701 words/);
});

test('--guide picks forms by path and by signs, worst first, within its limit', () => {
  const files = listed([
    form('race/minor'),
    form('race/worst', { p1: 3 }),
    form('race/elsewhere', { globs: ['src-tauri/src/**'] }),
    form('race/signs', { signs: 'setContent\\(' }),
    form('race/full', { block: { state: 'full', by: ['test:tests/a.test.mjs > it holds'] } }),
  ], { 'src/lib/a.ts': 'setContent(x)', 'src/lib/b.ts': '' });
  const ids = (...paths) => [...guide(files, paths).matchAll(/\((race\/\w+)\)/g)].map((match) => match[1]);
  assert.deepEqual(ids('src/lib/a.ts'), ['race/worst', 'race/minor', 'race/signs', 'race/full']);
  assert.deepEqual(ids('src/lib/b.ts'), ['race/worst', 'race/minor', 'race/full']);
  assert.ok(ids('src/lib/new.ts').includes('race/signs'), 'a file that does not exist yet gets every form its path calls for');
  assert.ok(ids('src/lib').includes('race/signs'), 'a folder stands for its files');
  assert.doesNotMatch(guide(files, ['src/lib/a.ts']).split('\n').find((line) => line.includes('race/full')), /right thing/);
  const many = listed(Array.from({ length: 300 }, (_, index) => form(`race/n${index}`)));
  const lines = guide(many, ['src/x.ts']).split('\n');
  const full = lines.filter((line) => line.includes('Do the right thing.'));
  const short = lines.filter((line) => /^- race\/n\d+: Title of race\/n\d+$/.test(line));
  assert.ok(full.length > 50 && lines.slice(0, full.length + 1).join(' ').split(/\s+/).length <= 900);
  assert.equal(full.length + short.length, 300, 'no form is left out');
  assert.match(lines.at(full.length + 1), /pnpm guard --form <id>/);
});

test('--form prints one form whole', () => {
  const files = listed([form('race/a', { helper: 'src/a.ts::load' })]);
  assert.match(describe(files, 'race/a'), /^Title of race\/a \(race\/a\)\. Do the right thing\. See src\/a\.ts::load\.\nBlocked in part by test:tests\/a\.test\.mjs > it holds\. x$/);
  assert.throws(() => describe(files, 'race/z'), /no form is called race\/z/);
});

// The commands, run in a small repository that holds this checkout's guard.
const environment = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('GIT_')));
function makeRepository(t) {
  const root = mkdtempSync(join(tmpdir(), 'second-brain-guard-test-'));
  t.after(() => rmSync(root, { recursive: true, force: true, maxRetries: 5 }));
  const run = (command, args, options = {}) => spawnSync(command, args, { cwd: root, encoding: 'utf8', env: environment, ...options });
  const git = (...args) => {
    const result = run('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', '-c', 'commit.gpgsign=false', '-c', 'core.autocrlf=false', ...args]);
    assert.equal(result.status, 0, result.stderr);
    return result.stdout.trim();
  };
  const put = (path, text) => {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
  };
  const commit = (message) => { git('add', '-A'); git('commit', '-qm', message); return git('rev-parse', 'HEAD'); };
  git('init', '-qb', 'main');
  for (const path of ['scripts/guard.mjs', 'scripts/guard', 'tests/fixtures/guard', '.githooks']) cpSync(join(repo, path), join(root, path), { recursive: true });
  const ids = [...rules.values()].filter(({ warning }) => !warning).flatMap((rule) => rule.forms.map((id) => [id, `guard:${rule.id}`]));
  put(FORMS, JSON.stringify({ kinds: [...new Set(ids.map(([id]) => id.split('/')[0]))].map((id) => ({ id })), forms: [...Map.groupBy(ids, ([id]) => id)].map(([id, by]) => form(id, block('part', by.map(([, name]) => name)))) }));
  put('docs/agents/defect-checklist.md', 'Read this first.');
  put(A, write);
  const base = commit('base');
  git('update-ref', 'refs/remotes/origin/main', base);
  return { root, run, git, put, commit, base, guard: (...args) => run(process.execPath, ['scripts/guard.mjs', ...args]) };
}

test('pnpm guard judges commits and the working tree', (t) => {
  const { git, put, commit, guard } = makeRepository(t);
  assert.equal(guard().status, 0, guard().stdout + guard().stderr);

  put(B, write);
  const untracked = guard();
  assert.equal(untracked.status, 1);
  assert.match(untracked.stdout, /b\.rs:2 .*fs::write[\s\S]*durable::replace/);
  assert.equal(guard('--head', 'HEAD').status, 0, '--head leaves the working tree out');

  const bad = commit('copy');
  assert.equal(guard('--head', bad).status, 1);
  assert.equal(guard('--base', bad).status, 0);
  const report = JSON.parse(guard('--json').stdout);
  assert.deepEqual([report.ok, report.head, report.problems[0].rule, report.problems[0].path], [false, bad, 'raw-write', B]);

  put(B, write.replace('    fs', '    // guard-allow raw-write: a scratch file\n    fs').replaceAll('\n', '\r\n'));
  assert.equal(guard().status, 0);
  assert.match(guard('--exceptions').stdout, /b\.rs:2 {2}raw-write: a scratch file/);
  assert.match(guard('--form', 'half-applied/write-in-place').stdout, /Do the right thing/);
  assert.equal(guard('--form', 'half-applied/no-such-form').status, 2);
  git('checkout', '-q', '.');
});

test('--staged judges what would be committed, whatever the working copy holds', (t) => {
  const { root, git, put, commit, guard } = makeRepository(t);
  const allowed = write.replace('    fs', '    // guard-allow raw-write: a scratch file\n    fs');
  put(B, write);
  git('add', '-A');
  put(B, 'fn save() {}\n');
  assert.equal(guard().status, 0);
  assert.equal(guard('--staged').status, 1);
  assert.equal(guard('--staged', '--rules-from', 'origin/main').status, 1);
  const report = JSON.parse(guard('--staged', '--json').stdout);
  assert.deepEqual([report.problems[0].path, report.head], [B, git('write-tree')]);

  put(B, allowed);
  git('add', '-A');
  put(B, write);
  put('src-tauri/src/untracked.rs', write);
  put('src/staged.ts', '');
  git('add', 'src/staged.ts');
  rmSync(join(root, 'src/staged.ts'));
  assert.match(guard('--staged', '--guide').stdout, /\(half-applied\/write-in-place\)/);
  assert.equal(guard().status, 1);
  assert.equal(guard('--staged').status, 0);
  assert.match(guard('--staged', '--exceptions').stdout, /b\.rs:2 {2}raw-write/);

  // The list of known mistakes is read from the index too.
  const list = readFileSync(join(repo, 'docs/agents/defect-checklist.md'), 'utf8');
  put('docs/agents/defect-checklist.md', list + 'word '.repeat(701));
  git('add', 'docs');
  put('docs/agents/defect-checklist.md', list);
  assert.match(guard('--staged').stdout, /it must exist and stay within 700/);
  assert.equal(guard('--staged', '--head', 'HEAD').status, 2);
  commit('x');
});

test('a merge being committed answers only for its own side', (t) => {
  const { run, git, put, commit, guard } = makeRepository(t);
  git('checkout', '-qb', 'topic');
  put('src/a.ts', 'mine');
  commit('topic');
  git('checkout', '-q', 'main');
  put('src/a.ts', 'theirs');
  put(B, write);
  git('update-ref', 'refs/remotes/origin/main', commit('main moved on'));
  git('checkout', '-q', 'topic');
  assert.notEqual(run('git', ['merge', '-q', 'main'], { env: { ...environment, GIT_AUTHOR_NAME: 't', GIT_AUTHOR_EMAIL: 't@example.com', GIT_COMMITTER_NAME: 't', GIT_COMMITTER_EMAIL: 't@example.com' } }).status, 0);
  assert.equal(guard('--staged').status, 2, 'an index with conflicts cannot be judged');
  put('src/a.ts', 'both');
  git('add', '-A');
  assert.equal(guard('--staged').status, 0, guard('--staged').stdout);
  assert.equal(guard().status, 0);
  put('src-tauri/src/c.rs', write);
  git('add', '-A');
  assert.equal(guard('--staged').status, 1);
});

test('no file escapes by its encoding, a rename or a link', { skip: process.platform === 'win32' && 'needs symbolic links' }, (t) => {
  const { root, run, git, put, commit, base, guard } = makeRepository(t);
  const home = '/home/' + 'somebody/x';
  const reds = {
    'docs/run.log': Buffer.from(`\uFEFFin ${home}\r\n`, 'utf16le'),
    'docs/no-mark.log': Buffer.from(`in ${home}\r\n`, 'utf16le'),
    'docs/data.db': Buffer.concat([Buffer.from([0, 1, 255, 0]), Buffer.from(home), Buffer.from([0])]),
    'docs/latin.txt': Buffer.concat([Buffer.from([0xe9, 0x20]), Buffer.from(home)]),
    'src-tauri/src/zero.rs': Buffer.from(`// \0\r\n${write.replaceAll('\n', '\r\n')}`),
    'src-tauri/src/mark.rs': Buffer.from(`\uFEFF${write}`),
    'src-tauri/src/latest.rs': write,
    'src-tauri/src/large.rs': `${'// filler\n'.repeat(100000)}${write}`,
  };
  for (const [path, bytes] of Object.entries(reds)) {
    put(path, bytes);
    assert.equal(guard().status, 1, path);
    git('add', '-A');
    assert.equal(guard('--staged').status, 1, path);
    assert.match(guard('--staged').stdout, new RegExp(path.replaceAll('.', '\\.')));
    git('rm', '-qf', path);
  }

  git('mv', A, 'src-tauri/src/renamed.rs');
  assert.equal(guard('--staged').status, 0);
  put(A, write);
  git('add', '-A');
  assert.equal(guard('--staged').status, 1, 'the renamed file and a new one under its old name');
  git('rm', '-qf', A, 'src-tauri/src/renamed.rs');
  commit('deleted');
  put(A, write + write);
  assert.equal(guard().stdout.match(/a\.rs:/g).length, 1, 'a file that comes back keeps its old hit');
  rmSync(join(root, A));

  put('elsewhere/a.rs', write);
  symlinkSync('../../elsewhere/a.rs', join(root, B));
  const linked = (...args) => {
    assert.match(guard(...args).stderr, /b\.rs is a link/, args.join(' '));
    assert.equal(guard(...args).status, 2);
  };
  linked();
  git('add', '-A');
  linked('--staged');
  commit('link');
  linked('--head', 'HEAD');
  // A whole folder can be a link too, or a repository of its own.
  git('rm', '-qf', B);
  commit('no link');
  const clean = git('rev-parse', 'HEAD');
  for (const folder of ['src', 'src-tauri', 'scripts', 'tests', 'docs', '.github', '.claude', 'crates', 'worker.rs', 'logo.png']) {
    git('rm', '-rqf', '--ignore-unmatch', folder);
    rmSync(join(root, folder), { recursive: true, force: true });
    symlinkSync('elsewhere', join(root, folder));
    const outside = (...args) => run(process.execPath, [join(repo, 'scripts/guard.mjs'), ...args]).stderr;
    assert.ok(outside().includes(`${folder} is a link`), folder);
    git('add', '-A');
    assert.ok(outside('--staged').includes(`${folder} is a link`), folder);
    git('update-index', '--cacheinfo', `160000,${clean},${folder}`);
    assert.ok(outside('--staged').includes(`${folder} is a link`), folder);
    rmSync(join(root, folder));
    git('reset', '-q', '--hard');
  }
  // Among a report's evidence a link is read as the path it leads to, on every side.
  put('src/main.ts', 'run();\n');
  symlinkSync('../elsewhere', join(root, 'docs/link'));
  assert.equal(guard().status, 0, guard().stderr);
  git('add', '-A');
  assert.equal(guard('--staged').status, 0);
  rmSync(join(root, 'docs/link'));
  symlinkSync(home, join(root, 'docs/link'));
  assert.equal(guard().status, 1);
  git('add', '-A');
  assert.equal(guard('--staged').status, 1);
  git('rm', '-qf', 'docs/link');
  assert.equal(run('git', ['init', '-q', 'src/inner']).status, 0);
  put('src/inner/a.ts', 'x');
  assert.match(guard().stderr, /src\/inner\/ is a link or a repository of its own/);

  git('branch', 'old', base);
  const shallow = join(root, 'shallow');
  git('clone', '-q', '--depth', '1', '--no-single-branch', `file://${root}`, shallow);
  git('-C', shallow, 'update-ref', 'refs/remotes/origin/main', 'refs/remotes/origin/old');
  assert.equal(run(process.execPath, ['scripts/guard.mjs'], { cwd: shallow }).status, 2, 'a history without the merge base');
});

test('pnpm guard fails closed', (t) => {
  const { root, git, put, guard } = makeRepository(t);
  for (const [path, text] of [['src/a.ts', "if (a) /'/.test(b"], [B, 'fn a() { "'], ['tests/b.test.mjs', 'f(`']]) {
    put(path, text);
    assert.equal(guard().status, 2, path);
    assert.match(guard().stderr, new RegExp(`${path.replaceAll('.', '\\.')}:1 cannot be read`));
    rmSync(join(root, path));
  }
  assert.equal(guard('--base', 'no-such-commit').status, 2);
  assert.equal(guard('--unknown').status, 2);
  assert.equal(guard('stray').status, 2);
  assert.equal(guard('--rules-from', 'no-such-commit').status, 2);
  rmSync(join(root, 'tests/fixtures/guard/raw-write'), { recursive: true });
  assert.match(guard().stderr, /without a bad and a good sample: raw-write/);
  assert.equal(guard().status, 2);
  git('checkout', '-q', '.');
  git('rm', '-qr', 'src-tauri');
  assert.match(guard().stderr, /no source file/);
  git('reset', '-q', '--hard');
  git('update-ref', '-d', 'refs/remotes/origin/main');
  assert.equal(guard().status, 2);
});

test("main's rules bind a branch that loosened its own", (t) => {
  const { git, put, commit, guard } = makeRepository(t);
  put('scripts/guard/rules/raw-write.mjs', readFileSync(join(repo, 'scripts/guard/rules/raw-write.mjs'), 'utf8').replace(/scan: .*/, 'scan: () => [],'));
  put(B, write);
  commit('loosen');
  assert.equal(guard().status, 0);
  const bound = guard('--rules-from', 'origin/main');
  assert.equal(bound.status, 1);
  assert.match(bound.stdout, /raw-write/);

  git('rm', '-qr', 'scripts', 'tests');
  const bare = commit('a commit without the guard');
  git('checkout', '-q', 'HEAD^');
  const none = guard('--rules-from', bare);
  assert.equal(none.status, 0);
  assert.match(none.stdout, /no rules yet/);
});

test('the push hook checks each pushed commit and asks review.py for this repository only', { skip: process.platform === 'win32' && 'needs a python3 on PATH' }, (t) => {
  const { root, run, put, commit, base } = makeRepository(t);
  const home = join(root, 'home');
  put('home/sb-sol/review.py', 'import sys, os\nopen(os.environ["ASKED"], "a").write(" ".join(sys.argv[1:]) + "\\n")\nsys.exit(int(os.environ.get("ANSWER", "0")))\n');
  put('.gitignore', 'home\nasked\n');
  const asked = join(root, 'asked');
  const zeros = '0'.repeat(40);
  const push = (url, sha, answer = '0') => {
    rmSync(asked, { force: true });
    const result = run('sh', ['.githooks/pre-push', 'origin', url], { input: `refs/heads/x ${sha} refs/heads/x ${zeros}\n`, env: { ...environment, HOME: home, ASKED: asked, ANSWER: answer } });
    return [result.status, existsSync(asked) ? readFileSync(asked, 'utf8').trim() : null];
  };
  const ours = 'https://github.com/zulucode-design/second-brain.git';
  assert.deepEqual(push(ours, base), [0, `--may-push ${base} refs/heads/x`]);
  for (const url of ['git@github.com:zulucode-design/second-brain', 'https://github.com/zulucode-design/second-brain/', 'https://github.com/Zulucode-Design/Second-Brain.git']) assert.deepEqual(push(url, base, '4'), [1, `--may-push ${base} refs/heads/x`], url);
  assert.deepEqual(push('https://github.com/zulucode-design/second-brain-kiro.git', base, '4'), [0, null]);
  assert.deepEqual(push(ours, zeros, '4'), [0, null], 'deleting a branch pushes no code');
  put(B, write);
  assert.deepEqual(push(ours, commit('bad')), [1, null], 'the guard comes first');
  rmSync(join(home, 'sb-sol/review.py'));
  assert.deepEqual(push(ours, base), [1, null], 'without the review script nothing says that the commit was reviewed');
  assert.deepEqual(push('https://github.com/zulucode-design/second-brain-kiro.git', base), [0, null]);
});

test('the commit hook runs the guard, and installing sets it up only at the root of a checkout', (t) => {
  const { root, run, git, put } = makeRepository(t);
  const install = (cwd, env = {}) => run(process.execPath, [join(repo, 'scripts/guard/install-hooks.mjs')], { cwd, env: { ...environment, CI: '', ...env } });
  const hooks = () => run('git', ['config', '--local', 'core.hooksPath']).stdout.trim();
  assert.equal(install(join(root, 'scripts')).status, 0);
  assert.equal(install(root, { CI: 'true' }).status, 0);
  assert.equal(hooks(), '');
  const outside = mkdtempSync(join(tmpdir(), 'second-brain-guard-test-'));
  t.after(() => rmSync(outside, { recursive: true, force: true }));
  assert.equal(install(outside).status, 0);
  assert.equal(install(root).status, 0);
  assert.equal(hooks(), '.githooks');

  put(B, write);
  git('add', '-A');
  const refused = run('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', 'commit', '-qm', 'bad']);
  assert.notEqual(refused.status, 0);
  assert.match(refused.stdout + refused.stderr, /raw-write/);

  // Git hands the hook an index of its own for `commit -a` and `commit <path>`.
  const attempt = (...args) => run('git', ['-c', 'user.name=t', '-c', 'user.email=t@example.com', 'commit', '-qm', 'x', ...args]).status;
  put(B, 'fn save() {}\n');
  assert.notEqual(attempt(), 0, 'the staged write is what the commit would hold');
  assert.equal(attempt('-a'), 0);
  put(B, write);
  put('note.txt', 'x');
  git('add', 'note.txt');
  assert.notEqual(attempt(B), 0);
  assert.equal(attempt('note.txt'), 0, 'the bad working copy is not part of this commit');
});

test('the pull request text names the head and closes no issue by accident', () => {
  const head = 'a7b5c66b4d77e4e3c7f3fe498968e323fc6e823e';
  const check = (body, sha = head) => spawnSync(process.execPath, [join(repo, 'scripts/guard/pr-body.mjs')], { encoding: 'utf8', env: { ...process.env, PR_BODY: body, HEAD_SHA: sha } });
  for (const line of [`Final review: ${head}`, `**Final review:** \`${head}\` (Sol)`, `- Final review: ${head.slice(0, 9)}`]) assert.equal(check(`Text.\r\n\r\n${line}\r\n\r\nCloses #1.`).status, 0, line);
  assert.match(check('Closes #1.').stderr, /no "Final review/);
  assert.match(check(`Final review: ${'b'.repeat(40)}`).stderr, /the head is a7b5c66/);
  assert.equal(check(`Final review: ${head}`, '').status, 1);
  for (const phrase of ['This PR does not close #137', "It doesn't fully fix #137", 'This will never resolve zulucode-design/second-brain#137']) assert.match(check(`Final review: ${head}\n\n${phrase}.`).stderr, /closes the issue whatever/, phrase);
  // Any keyword inside a sentence may be a slip, whatever the words around it.
  for (const text of ['By itself this hardly closes #137.', 'The next change is the one that fixes\nhttps://github.com/zulucode-design/second-brain/issues/137', 'It is too early to say that this\ncloses #137.', '- a step towards the rest, not yet\n  closes: GH-137', '| #138 | resolved #137 |']) {
    assert.match(check(`Final review: ${head}\n\n${text}`).stderr, /closes the issue whatever/, text);
  }
  for (const text of ['This does not change the format.\n\nCloses #137. Part of #138, which is not fixed.', '## Issues\nCloses #137, closes #138 and fixes #139.', 'Done here:\n- Closes #137\n* **Fixes #138**\n2. Resolves zulucode-design/second-brain#139', 'Closes #137\nCloses #138', 'It closes the window and fixes 3 faults.']) {
    assert.equal(check(`Final review: ${head}\n\n${text}`).status, 0, text);
  }
});
