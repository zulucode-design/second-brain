import assert from 'node:assert/strict';
import test from 'node:test';
import { loadRules, newHits, samples } from '../scripts/guard/check.mjs';
import { isScript, mask } from '../scripts/guard/source.mjs';

const rules = await loadRules();
const count = (id, now, before = {}) => newHits(rules.find((rule) => rule.id === id), new Map(Object.entries(now)), new Map(Object.entries(before))).length;
const A = 'src-tauri/src/a.rs';
const B = 'src-tauri/src/b.rs';
const STATE = { 'src-tauri/src/state.rs': 'pub struct AppState {\n    pub config: Mutex<C>,\n    pub semantic_index: Mutex<S>,\n}\n' };

// Code can be written in many ways that mean the same, and a rule must not depend on which. So every sample
// is judged again after each of these changes, which work on its tokens and on what stands between them.
const TOKENS = /"\s*"|'\s*'|`\s*(?:`|\$\{)|\$\{|r#\w+|'\w+|\d[\w.]*|[\w$]+|[=!<>&|?+\-*/%^.:]+|\S/g;
const IS_WORD = /^[\w$]/;
const KEYWORDS = /^(?:if|while|for|switch|catch|with|match|pub|return|await|in|else|function|let|async)$/;

/** The tokens of a file. `gap` stands before each, and is free when it holds only space and comments. */
function tokensOf(path, text) {
  const tokens = [...mask(path, text).matchAll(TOKENS)].map(({ 0: shown, index }) => ({ text: text.slice(index, index + shown.length), at: index }));
  tokens.forEach((token, i) => {
    token.gap = text.slice(i ? tokens[i - 1].at + tokens[i - 1].text.length : 0, token.at);
    token.free = i > 0 && /^(?:\s|\/\/[^\n]*\n|\/\*[^]*?\*\/)*$/.test(token.gap) && !tokens[i - 1].text.endsWith('${');
  });
  return tokens;
}

/** The token that ends what starts at `from`: the first that `stops` outside any bracket, or -1 before that. */
function endOf(tokens, from, stops) {
  let depth = 0;
  for (let i = from; i < tokens.length; i += 1) {
    if (!depth && stops(i)) return i;
    if (/^[([]$|\{$/.test(tokens[i].text)) depth += 1;
    if (/^[)\]}]$/.test(tokens[i].text) && (depth -= 1) < 0) return -1;
  }
  return -1;
}

// Each changes the tokens or their gaps in place. `rust` tells the language.
const CHANGES = {
  'no optional space': (tokens, rust) => tokens.forEach((token, i) => {
    if (!token.free) return;
    const before = tokens[i - 1].text;
    const joins = (IS_WORD.test(before.at(-1)) && IS_WORD.test(token.text)) || (/[=!<>&|?+\-*/%^.:]$/.test(before) && /^[=!<>&|?+\-*/%^.:]/.test(token.text));
    // Without a semicolon the end of the line may end a statement of a script.
    token.gap = joins ? ' ' : !rust && token.gap.includes('\n') && !/^[;{(,[=]$/.test(before) ? '\n' : '';
  }),
  'more space and line breaks': (tokens, rust) => tokens.forEach((token, i) => {
    const before = tokens[i - 1]?.text;
    if (!token.free || (IS_WORD.test(before) && IS_WORD.test(token.text))) return;
    // Here a script may not break its line, or means something else when it does.
    token.gap += !rust && (/^(?:return|throw|yield|async|break|continue)$/.test(before) || /^(?:=>|\+\+|--|\/)/.test(token.text)) ? '  ' : '\n  ';
  }),
  'a comment between tokens': (tokens) => tokens.forEach((token) => { if (token.free) token.gap += '/* ) ; { */ '; }),
  'a trailing comma': (tokens, rust) => tokens.forEach((token, i) => {
    const before = tokens[i - 1];
    const call = token.text === '(' && (/^[a-zA-Z_$][\w$]*$/.test(before?.text) && !KEYWORDS.test(before.text));
    const object = token.text === '{' && !rust && token.free && /^[(,=:]$/.test(before.text);
    if (!call && !object) return;
    const end = endOf(tokens, i + 1, (at) => /^[)}]$/.test(tokens[at].text));
    if (end > i + 1 && tokens[end - 1].text !== ',') tokens[end].gap += ',';
  }),
  'brackets around the right side': (tokens) => tokens.forEach((token, i) => {
    if (!/^(?:=|\?\?=|\|\|=|&&=)$/.test(token.text) || !tokens[i + 1]?.free) return;
    const before = tokens.slice(0, i).map(({ text }) => text);
    const statement = before.slice(before.findLastIndex((text) => /^[;{}]$/.test(text)) + 1);
    if (statement.includes('type')) return;
    const condition = /^(?:if|while)$/.test(statement[0]) || statement.join(' ').startsWith('else if');
    const end = endOf(tokens, i + 1, (at) => /^[;,]$/.test(tokens[at].text) || (tokens[at].text === 'else' && tokens[at - 1].text !== '}') || (condition && tokens[at].text === '{'));
    if (end < 0 || tokens[end].text === ',') return;
    tokens[i + 1].gap += '(';
    tokens[end].gap += ')';
  }),
  'mut on bindings': (tokens, rust) => rust && tokens.forEach((token, i) => {
    const text = (at) => tokens[i + at]?.text ?? '';
    const name = /^(?!(?:mut|ref|self|_)$)[a-z_]\w*$/.test(token.text);
    const bound = text(-1) === 'let' || text(-1) === 'for' || (text(-1) === '(' && /^(?:Ok|Some)$/.test(text(-2)) && text(1) === ')' && /^(?:let|\|)$/.test(text(-3)))
      || (text(-1) === '|' && text(1) === '|' && /^(?:[(=,]|move)$/.test(text(-2)));
    const head = tokens.slice(0, i).findLastIndex(({ text: word }) => word === 'fn');
    const parameter = head >= 0 && text(1) === ':' && /^[(,]$/.test(text(-1)) && endOf(tokens, head + 3, (at) => at === i) === i;
    if (name && (bound || parameter)) token.text = `mut ${token.text}`;
  }),
  'type arguments on a call': (tokens, rust) => rust && tokens.forEach((token, i) => {
    if (token.text === '(' && /^\w+$/.test(tokens[i - 1]?.text) && /^(?:::|\.)$/.test(tokens[i - 2]?.text)) token.gap += '::<_, Vec<fn() -> u8>, [Vec<u8>; 1 << 3], ([u8; 8 >> 1], u8), { 2 > 1 }>';
  }),
  'a method called through ?.': (tokens, rust) => !rust && tokens.forEach((token, i) => {
    if (token.text !== '.' || tokens[i + 2]?.text !== '(' || /^\d/.test(tokens[i - 1].text)) return;
    token.text = '?.';
    tokens[i + 1].text += '?.';
  }),
};

const made = new Set();

/** Hands on the files as they are, and once more for each change that applies to them. */
function each(files, judge) {
  judge(files, JSON.stringify(files));
  for (const [name, change] of Object.entries(CHANGES)) {
    const changed = Object.fromEntries(Object.entries(files).map(([path, text]) => {
      if (!path.endsWith('.rs') && !isScript(path)) return [path, text];
      const tokens = tokensOf(path, text);
      const last = tokens.at(-1);
      const rest = last ? text.slice(last.at + last.text.length) : text;
      change(tokens, path.endsWith('.rs'));
      return [path, tokens.map((token) => token.gap + token.text).join('') + rest];
    }));
    if (Object.keys(files).every((path) => files[path] === changed[path])) continue;
    made.add(name);
    judge(changed, `${name}: ${JSON.stringify(changed)}`);
  }
}

// A check that was never seen to fail is not trusted, so every rule must go red on old code.
for (const rule of rules) {
  const all = samples(rule.id);

  test(`${rule.id} has a bad and a good sample`, () => {
    assert.ok(all.some(({ bad }) => bad));
    assert.ok(all.some(({ bad }) => !bad));
  });

  for (const { name, bad, files, base } of all) {
    test(`${rule.id} ${bad ? 'fails on' : 'accepts'} ${name}, however it is written`, () => {
      const wanted = newHits(rule, files, base).length;
      assert.equal(wanted > 0, bad);
      // Both trees are changed alike: a sample is about the code, not about its layout.
      const both = Object.fromEntries([...files].map(([path, text]) => [path, text]).concat([...base].map(([path, text]) => [`base:${path}`, text])));
      each(both, (changed, how) => {
        const tree = (kept) => new Map(Object.entries(changed).filter(([path]) => path.startsWith('base:') === kept).map(([path, text]) => [path.replace(/^base:/, ''), text]));
        const hits = newHits(rule, tree(false), tree(true));
        assert.equal(hits.length, wanted, how);
        for (const { path, line } of hits) assert.ok(path && line > 0);
      });
    });
  }
}

test('type arguments hide no code after them, and stop the guard when their end is unclear', () => {
  const at = (body) => ({ [A]: `fn save() {\n    ${body}\n}\n` });
  assert.equal(count('raw-write', at('let bytes = from_fn::<_, {1 << 3}, _>(|i| i); fs::write(path, bytes)?; if x > 0 && y > 0 {}')), 1);
  assert.equal(count('raw-write', at('fs::write::<_, [u8; 1 << 3]>(path, bytes)?;')), 1);
  for (const open of ['read::<B(c);', 'read::<B; fs::write(path, bytes)?;', 'read::<[u8; 3>(b);', 'read::<u8]>(b);']) assert.throws(() => count('raw-write', at(open)), /a\.rs:\d+ cannot be read: /);
});

test('a guard counts as held where the scan cannot tell, however it is written', () => {
  const source = (body, more = '') => `async fn read(state: &AppState) {\n    let config = state.config.lock();\n}\n${more}async fn open(state: &AppState) {\n${body}\n}\n`;
  const hits = (body, more) => count('lock-order', { ...STATE, [A]: source(body, more) }, STATE);
  const [slot, config] = ['let slot = state.semantic_index.lock().unwrap();', 'let config = state.config.lock();'];
  for (const body of [
    `${slot} if done { drop(slot); } ${config}`, `${slot} if done { drop(slot); return; } ${config}`, `${slot} match done { true => drop(slot), _ => {} } ${config}`,
    `${slot} if done { let n = slot.map(|one| one.len()); } ${config}`, `${slot} if done { keep(slot); } ${config}`, `${slot} let kept = Kept { slot }; ${config}`,
    `${slot} done.then(|| drop(slot)); ${config}`, `${slot} let slot = slot.clone(); drop(slot); ${config}`, `${slot} for slot in list { drop(slot); ${config} }`,
    `${slot} if let Some(slot) = slot.as_ref() { drop(slot); ${config} }`, `${slot} if done { drop(slot); } else { ${config} }`,
    `let kept = Some(state.semantic_index.lock().unwrap()); ${config}`, `let (a, b) = (state.semantic_index.lock().unwrap(), 1); ${config}`, `let slot = &mut *state.semantic_index.lock().unwrap(); ${config}`,
    `let part = &state.semantic_index.lock().unwrap().part; ${config}`, `let kept = match state.semantic_index.lock() { Ok(one) => Some(one), Err(_) => None }; ${config}`,
    `list.push(state.semantic_index.lock().unwrap()); ${config}`, `let kept = state.semantic_index.lock().map(|slot| Kept { slot }); ${config}`, `let slot = { state.semantic_index.lock().unwrap() }; ${config}`,
    `let later = || { ${config} }; ${slot} later();`, `let later = async { ${config} }; ${slot} later.await;`, `${slot} spawn(state.config.lock().unwrap().clone());`,
    `${slot} read(state).await;`, 'let pending = read(state);', 'join!(read(state), other());', 'timeout(LIMIT, read(state)).await;', 'return read(state);', 'run(read(state)).await;',
    'spawn(async move { let pending = read(state); pending.await; });', 'spawn(move || { let pending = read(state); wait(pending); });', 'spawn(name, async move { keep(read(state)); });',
    'app.on_event(move |event| { let pending = read(state); pending.await; });', 'spawn(wrap(read(state)));',
  ]) each({ [A]: source(body) }, (files, how) => assert.ok(count('lock-order', { ...STATE, ...files }, STATE) > 0, how));
  for (const body of [
    `${slot} drop(slot); ${config}`, `${slot} if done { drop(slot); ${config} return; }`, `{ ${slot} } ${config}`, `let n = state.semantic_index.lock().unwrap().len(); ${config}`,
    `let kept = *state.semantic_index.lock().unwrap(); ${config}`, `let n = match state.semantic_index.lock() { Ok(one) => one.len(), Err(_) => 0 }; ${config}`, `let n = count(&state.semantic_index.lock().unwrap()); ${config}`, `let n = state.semantic_index.lock().map(|slot| slot.len()); ${config}`,
    `let later = || { ${config} }; later(); ${slot}`, `${slot} spawn(move || { ${config} });`, `${slot} Self::spawn(name, async move { ${config} });`,
    `${slot} tauri::async_runtime::spawn(read(state));`, 'read(state).await;', 'runtime.block_on(read(state));', `if let Ok(slot) = state.semantic_index.lock() { slot.len(); } ${config}`,
  ]) each({ [A]: source(body) }, (files, how) => assert.equal(count('lock-order', { ...STATE, ...files }, STATE), 0, how));
  assert.ok(hits(`${slot} runtime.block_on(read(state));`) > 0);
  // The lock may come in as a parameter, also through a name and through one more function.
  const given = 'async fn load(config: &Mutex<C>) {\n    let config = config.lock();\n}\nasync fn pass(config: &Mutex<C>) {\n    load(config).await;\n}\n';
  for (const name of ['load', 'pass']) {
    for (const body of [`let pending = ${name}(&state.config);`, `let config = &state.config; let pending = ${name}(config);`, `spawn(async move { let pending = ${name}(&state.config); pending.await; });`]) assert.ok(hits(body, given) > 0, body);
    for (const body of [`${name}(&state.config).await;`, `let config = &state.config; ${name}(config)\n        .await;`, `spawn(name, ${name}(&state.config));`, `spawn(async move { ${name}(&state.config).await; });`]) assert.equal(hits(body, given), 0, body);
  }
  // What the scan reads of a function: its parameters behind type bounds, and a body behind an array type.
  const typed = 'fn count<F: Fn(u8) -> u8>(state: &AppState, each: F) -> [u8; 4] {\n    let config = state.config.lock();\n}\n';
  assert.ok(hits(`${slot} count(state, each);`, typed) > 0);
  assert.ok(hits(`${slot} inner::count(state, each);`, `mod inner {\n${typed}}\n`) > 0);
  assert.ok(count('lock-order', { ...STATE, [A]: `use crate::b as other;\nfn open(state: &AppState) {\n    ${slot}\n    other::count(state, each);\n}\n`, [B]: typed }, STATE) > 0);
});

// The ordinary ways to write each mistake, and honest code that looks like it.
const SHAPES = {
  'assign-awaited': ['scripts/a.mjs', ['failure = failure ?? await stop();', 'failure = failure || (await stop());', 'failure ??=\n  await stop();', 'failure = (failure ?? await stop());', 'run.failure = run.failure ?? await stop();'], ['failure = other ?? await stop();', 'const next = await stop(); failure ??= next;']],
  'confined-paths': [A, ['mut path: String', 'paths: Vec<String>', 'path : Option<std::path::PathBuf>', 'paths: Option<Vec<String>>', 'path: &str', 'path: Option<&\'_ Path>'].map((parameter) => `#[tauri::command]\nfn read(${parameter}) {\n    open();\n}`), ['#[tauri::command]\nfn read(theme: String, folder_id: String) {\n    open();\n}']],
  'dropped-error': [A, ['_ = fs::write(path, data);', 'let _: Result<(), _> = fs :: rename(a, b);', 'let _=fs::write(path,data);', 'let _ = file.write_all(data);', 'file.sync_all().ok();'], ['let _ = sender.send(1);', 'fs::write(path, data)?;', 'let _ = fs::write(path, data)?;']],
  'editor-update-flag': ['src/a.ts', ['e.commands.setContent (html);', 'e.commands\n  .setContent(html);', 'e.commands.setContent(html, { errorOnInvalidContent: emitUpdate });', 'e.commands.setContent(html, { emitUpdate: undefined });', 'e.commands.setContent(html, { parseOptions: { emitUpdate: false } });', 'e.commands.setContent(html, undefined);', 'e.setEditable(true);', 'e.setEditable(true, undefined);', 'e.setEditable (true, );', 'e.setEditable(true, silent);', 'e.commands.setContent(html, { emitUpdate });', 'e.commands.setContent(html, { emitUpdate: quiet });',
    'e.commands.setContent(html, { emitUpdate: false, ...options });', "e.commands.setContent(html, { emitUpdate: false, 'emitUpdate': true });", 'e.commands.setContent(html, { emitUpdate: false, emitUpdate: undefined });'],
    ['e.commands.setContent(html, { emitUpdate: false });', 'e.commands.setContent (html, { parseOptions, emitUpdate: false });', 'e.commands.setContent(html, { ...options, emitUpdate: true });', 'e.setEditable(on(1, 2), false);']],
  'fixed-sleep': ['src-tauri/src/a.rs', ['sleep(Duration::from_millis(50));', 'std::thread::sleep (Duration::from_millis(50));', 'tokio :: time :: sleep(Duration::from_millis(50)).await;'].map((line) => `#[cfg(test)]\nmod tests {\n    fn waits() { ${line} }\n}`), ['#[cfg(test)]\nmod tests {\n    fn sleep(ms: u64) { wait(ms); }\n}']],
  'http-client': [A, ['let c = Client :: new();', 'let c = reqwest::blocking::Client::builder ();', 'let c = reqwest::ClientBuilder::new();', 'let r = reqwest::get (url).await?;', 'let c = built.unwrap_or_else(Client::new);'], ['let c = HttpClient::new();', 'let c = local_client_builder()?;']],
  'raw-write': [A, ['std::fs::write (path, data)?;', 'fs\n    ::copy(a, b)?;', 'let f = File::create(path)?;', 'OpenOptions::new().write(true).truncate( true ).open(path)?;'], ['let f = File::create_new(path)?;', 'fs::read(path)?;']],
  'read-becomes-default': [A, ['let c = fs::read_to_string(path).unwrap_or_else(|_| String::new());', 'let c = serde_json::from_str (&text).ok();'], ['let c = fs::read_to_string(path).unwrap_or_else(|error| report(error));']],
  'weakened-guard': [A, ['#[allow (clippy::disallowed_methods)]\nfn save() {}', '#[cfg_attr (test, expect(clippy::all))]\nfn save() {}'], ['#[allow(dead_code)]\nfn save() {}']],
  'walk-errors-dropped': [A, ['let all = read_dir (path)?.flatten();', 'let Ok(all) = fs::read_dir(path) else { return Vec::new(); };', 'let Ok(entry) = entry else { continue };', 'let kind = match entry.file_type() { Ok(kind) => kind, Err(_) => continue };', 'if let Ok(mut entry) = entry { use_it(entry); }', 'if let Ok(entries) = path.read_dir() { use_all(entries); }'],
    ['let Ok(all) = fs::read_dir(path) else { return Err(failed()); };', 'let Ok(entry) = entry else { complete = false; continue; };', 'let Ok(note) = read_entry(path) else { continue };', 'if let Ok(note) = read_entry(path) { use_it(note); }']],
};
for (const [rule, [path, bad, good]] of Object.entries(SHAPES)) {
  test(`${rule} knows the ordinary ways to write its mistake`, () => {
    for (const body of bad) each({ [path]: `${body}\n` }, (files, how) => assert.equal(count(rule, files), 1, how));
    for (const body of good) each({ [path]: `${body}\n` }, (files, how) => assert.equal(count(rule, files), 0, how));
  });
}

test('each change was made to some sample', () => {
  assert.deepEqual(Object.keys(CHANGES).filter((name) => !made.has(name)), []);
});
