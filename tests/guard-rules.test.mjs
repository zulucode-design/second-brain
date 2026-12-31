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

test('a name imported as two things in one scope stops the guard, unless nothing uses it', () => {
  const twice = (body) => ({ [A]: `#[cfg(unix)]\nuse backend::Safe as Http;\n#[cfg(windows)]\nuse reqwest::Client as Http;\nfn open() {\n    ${body}\n}\n` });
  for (const rule of ['http-client', 'raw-write', 'dropped-error', 'walk-errors-dropped', 'read-becomes-default', 'fixed-sleep', 'confined-paths']) assert.throws(() => count(rule, twice('let client = Http::new();')), /a\.rs:6 cannot be read: `Http` is imported as backend::Safe and as reqwest::Client\. Give the two different names/);
  assert.equal(count('http-client', twice('let client: Option<Http> = None;')), 0);
});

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
    `let slot = state.semantic_index.lock().inspect(|slot| look(slot)); ${config}`, `let slot = state.semantic_index.lock().inspect_err(|error| log(error)).unwrap(); ${config}`, `let slot = state.semantic_index.lock().ok().ok_or(1)?; ${config}`,
    ...['unwrap_or(fallback)', 'ok().unwrap_or(fallback)', 'into_iter()', 'err()', 'unwrap_err()', 'expect_err("held")', 'map(|slot| slot.len())', 'some_later_adapter()'].map((step) => `let kept = state.semantic_index.lock().${step}; ${config}`),
    'spawn(async move { let pending = read(state); pending.await; });', 'spawn(move || { let pending = read(state); wait(pending); });', 'spawn(name, async move { keep(read(state)); });',
    `while state.semantic_index.lock().unwrap().iter().any(|x| { x.ok() }) && state.config.lock().unwrap().ok { go(); }`, `if state.semantic_index.lock().unwrap().ok(unsafe { 1 }) && state.config.lock().unwrap().ok { go(); }`,
    `if state.semantic_index.lock().unwrap().n == { 1 } && state.config.lock().unwrap().ok { go(); }`, `if unsafe { state.semantic_index.lock().unwrap().n } == state.config.lock().unwrap().n { go(); }`,
    'app.on_event(move |event| { let pending = read(state); pending.await; });', 'spawn(wrap(read(state)));',
  ]) each({ [A]: source(body) }, (files, how) => assert.ok(count('lock-order', { ...STATE, ...files }, STATE) > 0, how));
  for (const body of [
    `${slot} drop(slot); ${config}`, `${slot} if done { drop(slot); ${config} return; }`, `{ ${slot} } ${config}`, `let n = state.semantic_index.lock().unwrap().len(); ${config}`,
    `let kept = *state.semantic_index.lock().unwrap(); ${config}`, `let n = match state.semantic_index.lock() { Ok(one) => one.len(), Err(_) => 0 }; ${config}`, `let n = count(&state.semantic_index.lock().unwrap()); ${config}`, `let n = state.semantic_index.lock().map(|slot| slot.len()).unwrap_or(0); ${config}`, `let n = state.semantic_index.lock().map_err(|error| error.to_string()).map(|slot| slot.len()); ${config}`, `let n = match state.semantic_index.lock() { Ok(one) => Ok(one.len()), Err(error) => Err(error.to_string()) }; ${config}`, `let free = state.semantic_index.try_lock().is_ok(); ${config}`,
    `let later = || { ${config} }; later(); ${slot}`, `${slot} spawn(move || { ${config} });`, `${slot} Self::spawn(name, async move { ${config} });`,
    `${slot} tauri::async_runtime::spawn(read(state));`, 'read(state).await;', 'runtime.block_on(read(state));', `if let Ok(slot) = state.semantic_index.lock() { slot.len(); } ${config}`,
    `if done { state.semantic_index.lock().unwrap().touch() } else { ${config} }`, `let n = { state.semantic_index.lock().unwrap().len() }; ${config}`, `list.map(|x| { state.semantic_index.lock().unwrap().len() }).max(state.config.lock().unwrap().n);`,
  ]) each({ [A]: source(body) }, (files, how) => assert.equal(count('lock-order', { ...STATE, ...files }, STATE), 0, how));
  assert.ok(hits(`${slot} runtime.block_on(read(state));`) > 0);
  // The error of a poisoned lock holds the guard too, also one that a helper returns or that another error wraps.
  const taker = `fn take_index(state: &AppState) -> LockResult<MutexGuard<'_, S>> {\n    state.semantic_index.lock()\n}\n`;
  const wrapped = taker.replace('LockResult<MutexGuard<\'_, S>>', 'Result<MutexGuard<\'_, S>, Failure<\'_>>');
  const texts = taker.replace('LockResult<MutexGuard<\'_, S>>', 'Result<MutexGuard<\'_, S>, String>');
  assert.ok(hits(`let kept = take_index(state).map(|g| g.len()); ${config}`, wrapped) > 0);
  assert.equal(hits(`let kept = take_index(state).map(|g| g.len()); ${config}`, texts), 0);
  for (const inner of ['HashMap<String, String>', "HashMap<String, &'static str>", '(u8, String)']) {
    for (const [helper, wanted] of [[taker, true], [wrapped, true], [texts, false]]) {
      for (const kept of ['take_index(state).map(|g| g.len())', 'take_index(state).and_then(|g| check(g.len()))', 'match take_index(state) { Ok(g) => Ok(g.len()), Err(e) => Err(e) }']) {
        if (wanted || !kept.startsWith('match')) assert.equal(hits(`let kept = ${kept}; ${config}`, helper.replace(', S>', `, ${inner}>`)) > 0, wanted, `${inner} ${kept} ${helper}`);
      }
    }
  }
  for (const lock of ['take_index(state)', 'state.semantic_index.lock()']) {
    for (const rest of ['.map(|g| g.len())', '.and_then(|g| check(g.len()))', '.map_err(Failure::Poisoned).map(|g| g.len())', '.map_err(|error| Failure::Poisoned(error)).map(|g| g.len())', '.map_err(|e| e.into_inner()).map(|g| g.len())', '.map(|g| g.len()).map_err(|e| e.into_inner())', '.map_err(Failure).map_err(|e| e.0).and_then(|g| check(g.len()))']) assert.ok(hits(`let kept = ${lock}${rest}; ${config}`, taker) > 0, lock + rest);
    for (const error of ['e', 'e.into_inner()', 'e.0']) assert.ok(hits(`let kept = match ${lock} { Ok(g) => Ok(g.len()), Err(e) => Err(${error}) }; ${config}`, taker) > 0, lock + error);
    assert.equal(hits(`let n = ${lock}.map(|g| g.len()).map_err(|error| error.to_string())?; ${config}`, taker), 0, lock);
  }
  // A closure runs where the function calls it, under what that function holds there.
  const helper = (order) => `fn with_index(state: &AppState, each: impl Fn(&S)) {\n${order}\n}\n`;
  assert.ok(hits(`with_index(state, |slot| { ${config} });`, helper(`${slot} each(&slot);`)) > 0);
  assert.equal(hits(`with_index(state, |slot| { ${config} });`, helper(`{ ${slot} } each(&1);`)), 0);
  const behindTypes = `fn with_index(names: HashMap<String, Vec<String>>, then: fn(u8, u8) -> u8, state: &AppState, each: impl Fn(&S)) {\n${slot} each(&slot);\n}\n`;
  assert.ok(hits(`with_index(names, then, state, |slot| { ${config} });`, behindTypes) > 0);
  for (const size of ['1 << 4', '16 >> 1']) assert.ok(hits(`with_index(bytes, state, |slot| { ${config} });`, `fn with_index(bytes: [u8; ${size}], state: &AppState, each: impl Fn(&S)) {\n${slot} each(&slot);\n}\n`) > 0, size);
  assert.ok(hits(`${slot} reload(names, &state.config);`, 'fn reload(names: HashMap<String, String>, config: &Mutex<C>) {\n    let config = config.lock();\n}\n') > 0);
  // The lock may come in as a parameter, also through a name and through one more function.
  const given = 'async fn load(config: &Mutex<C>) {\n    let config = config.lock();\n}\nasync fn pass(config: &Mutex<C>) {\n    load(config).await;\n}\n';
  for (const name of ['load', 'pass']) {
    for (const body of [`let pending = ${name}(&state.config);`, `let config = &state.config; let pending = ${name}(config);`, `spawn(async move { let pending = ${name}(&state.config); pending.await; });`]) assert.ok(hits(body, given) > 0, body);
    for (const body of [`${name}(&state.config).await;`, `let config = &state.config; ${name}(config)\n        .await;`, `spawn(name, ${name}(&state.config));`, `spawn(async move { ${name}(&state.config).await; });`]) assert.equal(hits(body, given), 0, body);
  }
  // What the scan reads of a function: its parameters behind type bounds, and a body behind an array type.
  const typed = 'fn count<F: Fn([u8; 1 << 3]) -> u8>(state: &AppState, each: F) -> [u8; 4] {\n    let config = state.config.lock();\n}\n';
  assert.ok(hits(`${slot} count(state, each);`, typed) > 0);
  assert.ok(hits(`${slot} inner::count(state, each);`, `mod inner {\n${typed}}\n`) > 0);
  assert.ok(count('lock-order', { ...STATE, [A]: `use crate::b as other;\nfn open(state: &AppState) {\n    ${slot}\n    other::count(state, each);\n}\n`, [B]: typed }, STATE) > 0);
});

test('a chain is read whole around blocks, at any depth of closures', () => {
  for (const [rule, chain] of [
    ['walk-errors-dropped', 'let all = WalkDir::new(path).into_iter().filter_entry(|e| { let name = e.file_name(); shown(name) }).flatten();'],
    ['walk-errors-dropped', 'let all = WalkDir::new(path).into_iter().filter_map(|e| { let e = e.ok()?; Some(e.into_path()) });'],
    ['walk-errors-dropped', 'let all = WalkDir::new(path).into_iter().filter_entry(|e| { let name = e.file_name(); shown(name) }).filter_map(|e| { let e = e.ok()?; Some(e.into_path()) });'],
    ...['WalkDir::new(path).into_iter()', 'fs::read_dir(path)?'].flatMap((walk) => ['filter_map', 'map_while'].flatMap((step) => ['move |e|', '|mut e|', '|e: io::Result<Entry>|', '|e| -> Option<_>', 'move |e| -> Option<Vec<(u8, u8)>>'].flatMap((head) => [`${head} { let e = e.ok()?; Some(e.path()) }`, `${head} { e.ok() }`, `${head} { let Ok(e) = e else { return None }; Some(e.path()) }`, `${head} { if let Ok(e) = e { Some(e.path()) } else { None } }`, `${head} { match e { Ok(e) => Some(e.path()), Err(_) => None } }`]
      .concat('|(_i, e)| { let e = e.ok()?; Some(e.path()) }', 'move |(_i, e)| e.ok()')).map((closure) => ['walk-errors-dropped', `let all = ${walk}${closure.includes('_i') ? '.enumerate()' : ''}.${step}(${closure});`]))),
    ['walk-errors-dropped', 'keep(WalkDir::new(path).into_iter().filter_map(|mut e| { let e = e.ok()?; Some(e.into_path()) }));'],
    ['dropped-error', 'fs::rename(path, to).map(|_| { let done = (); done }).unwrap_or_default();'],
    ['dropped-error', 'fs::rename(path, to).map(|_| { let done = (); done }).ok();'],
    ['read-becomes-default', 'let n = fs::read(path).map(|bytes| { let n = bytes.len(); n }).unwrap_or(0);'],
    ['dropped-error', 'fs::write(path, json(&Config { a: 1, b: 2 })).ok();'],
    ['dropped-error', 'if let Err(_) = fs::write(path, json(&Config { a: 1 })) {}'],
    ['dropped-error', 'if let Ok(()) = fs::write(path, json(&Config { a: 1 })) { saved += 1; }'],
    ['dropped-error', 'match fs::write(path, json(&Config { a: 1 })) { Ok(()) => done(), Err(_) => {} }'],
    ['read-becomes-default', 'let Ok(text) = fs::read_to_string(place(&At { a: 1 })) else { return Config::default(); };'],
    ['walk-errors-dropped', 'let Ok(all) = fs::read_dir(place(&At { a: 1 })) else { return Vec::new(); };'],
    ['dropped-error', 'let _ = retry(Limit { times: 3 }, fs::write(path, data));'],
    ['dropped-error', 'fs::write(path, match kind { Kind::A => a(), _ => { warn(); b() } }).ok();'],
    ['read-becomes-default', 'let c = serde_json::from_value(json!({ "a": [1] })).unwrap_or_default();'],
    ['walk-errors-dropped', 'let all = WalkDir::new(path).into_iter().map(|e| match e { Ok(e) => Some(e), Err(e) => { log(e); None } }).flatten();'],
  ]) {
    let body = chain;
    for (let depth = 0; depth < 4; depth += 1) {
      each({ [A]: `fn run() {\n    ${body}\n}\n` }, (files, how) => assert.equal(count(rule, files), 1, `${depth}: ${how}`));
      body = `let first = 1; items.iter().for_each(|item| { let one = item; ${body} last(|x| { a(x); b(x) }); });`;
    }
  }
});

test('a block inside a call is not the body of the `if` around it', () => {
  const calls = ['fs::rename(path, to).map(|_| { let done = (); done })', 'fs::write(path, json(&Config { a: 1 }))', 'fs::write(path, json(&Config {}))'];
  for (const call of calls) {
    for (const [body, wanted] of [
      [`if let Ok(()) = ${call} { saved += 1; } else { return Err(error); }`, 0], [`if let Ok(()) = ${call} { saved += 1; }`, 1],
      [`if let Err(error) = ${call} { return Err(error); }`, 0], [`if let Err(_) = ${call} {}`, 1],
      [`let saved = all(${call}, Limit { times: 3 }, fs::write(path, data)).is_ok();`, 0], [`all(${call}, Limit { times: 3 }, fs::write(path, data)).is_ok();`, 1],
      [`match ${call} { Ok(()) => done(), Err(error) => return Err(error) }`, 0], [`match ${call} { Ok(()) => done(), Err(_) => {} }`, 1],
    ]) each({ [A]: `fn run() {\n    ${body}\n}\n` }, (files, how) => assert.equal(count('dropped-error', files), wanted, how));
  }
});

test('a `match` or an `if` inside a call or an array is read with what it looks at', () => {
  for (const [rule, value] of [
    ['dropped-error', 'match fs::rename(a, b) { Ok(()) => done(), Err(_) => {} }'], ['dropped-error', 'if let Ok(()) = fs::rename(a, b) { done() }'], ['dropped-error', 'if let Err(_) = fs::write(path, json(&Config { a: 1 })) {}'],
    ['read-becomes-default', 'match fs::read_to_string(path) { Ok(text) => text, Err(_) => String::new() }'], ['read-becomes-default', 'if let Ok(text) = fs::read_to_string(path) { text } else { String::new() }'],
    ['walk-errors-dropped', 'match fs::read_dir(path) { Ok(all) => all, Err(_) => return Vec::new() }'], ['walk-errors-dropped', 'if let Ok(all) = fs::read_dir(path) { use_it(all) }'],
    ['raw-write', 'match fs::write(path, data) { Ok(()) => 1, Err(e) => fail(e) }'], ['http-client', 'match reqwest::Client::new() { client => client }'],
  ]) {
    for (const body of [`consume(${value});`, `let all = [first, ${value}];`, `consume(Kept { value: ${value} }, last(|x| { a(x); b(x) }));`, `items.iter().for_each(|item| { let one = item; consume(1, ${value}); });`, `if ready(${value}) { go(); }`]) {
      each({ [A]: `fn run() {\n    ${body}\n}\n` }, (files, how) => assert.equal(count(rule, files), 1, how));
    }
  }
  for (const value of ['match fs::rename(a, b) { Ok(()) => done(), Err(error) => fail(error) }', 'if let Ok(()) = fs::rename(a, b) { done() } else { fail() }', 'if let Err(error) = fs::rename(a, b) { fail(error) } else if ready { go() } else { done() }']) {
    each({ [A]: `fn run() {\n    consume(${value});\n}\n` }, (files, how) => assert.equal(count('dropped-error', files), 0, how));
  }
});

// Each mistake as a value, and honest code that looks like it, in every ordinary place that a value can stand.
const MISTAKES = {
  'dropped-error': ['match fs::rename(a, b) { Ok(()) => 1, Err(_) => {} }', 'match mode { A => drop(durable::replace(p, load()?, mode)), B => go() }', 'match mode { A => drop(file()?.write_all(bytes)), B => go() }', 'match mode { A => drop(file()?.flush().await.map_err(text)), B => go() }', 'match mode { A => drop(fs::write(p, d)), B => go() }', 'match mode { A => go(), B => drop(retry(|| fs::write(p, d))) }', 'if let Ok(()) = fs::rename(a, b) { done() }', 'if let Err(_) = fs::write(p, json(&C { a: 1 })) {}'],
  'read-becomes-default': ['fs::read_to_string(p).unwrap_or_default()', 'fs::read(p).map(|b| { let n = b.len(); n }).unwrap_or(0)', 'match fs::read_to_string(p) { Ok(t) => t, Err(_) => String::new() }', 'serde_json::from_str::<C>(&t).ok()', 'if let Ok(t) = fs::read_to_string(p) { t } else { String::new() }', 'fs::read_to_string(p).map_or(0, |t| { let n = t.len(); n })', 'serde_json::from_value(json!({ "a": 1 })).unwrap_or_else(|_| C { a: 1 })'],
  'walk-errors-dropped': ['WalkDir::new(p).into_iter().flatten().count()', 'WalkDir::new(p).into_iter().filter_map(|e| e.ok()).map(|e| { let p = e.path(); p }).collect::<Vec<_>>()', 'WalkDir::new(p).into_iter().filter_entry(|e| !hidden(e)).filter_map(Result::ok).count()', 'WalkDir::new(p).min_depth(1).into_iter().filter_map(|e| match e { Ok(e) => Some(e), Err(_) => None }).count()', 'fs::read_dir(p).map(|d| d.flatten().count()).unwrap_or(0)', 'WalkDir::new(p).into_iter().filter_map(|e| { let Ok(e) = e else { return None; }; Some(e) }).count()', 'WalkDir::new(p).into_iter().filter_map(|e| if let Ok(e) = e { Some(e) } else { None }).count()', 'WalkDir::new(p).into_iter().filter_map(|e| e.as_ref().ok().map(|e| e.path().to_path_buf())).count()', 'WalkDir::new(p).into_iter().filter_map(|e| e.inspect(|e| { a(e); b(e) }).ok()).count()', 'fs::read_dir(p)?.map_while(|e| -> Option<_> { e.as_ref().ok().map(|e| e.path()) }).count()', 'WalkDir::new(p).into_iter().filter_map(|e| { if let Ok(e) = e { return Some(e); } None }).count()', 'WalkDir::new(p).into_iter().collect::<Vec<_>>().into_iter().filter_map(|e| match e { Ok(e) => Some(e), Err(_) => None }).count()', 'fs::read_dir(p)?.collect::<Vec<io::Result<_>>>().into_iter().map_while(|e| e.as_ref().ok().map(|e| e.path())).count()', 'WalkDir::new(p).into_iter().collect::<Result<Vec<_>, _>>()?.into_iter().map(|e| fs::read_dir(e.path())).filter_map(|e| match e { Ok(e) => Some(e), Err(_) => None }).count()', 'WalkDir::new(p).into_iter().map(|e| keep(e, names.iter().collect::<Result<Vec<_>, _>>()?)).filter_map(|e| if let Ok(e) = e { Some(e) } else { None }).count()', 'WalkDir::new(p).into_iter().filter_map(|e| match &e { Ok(e) => Some(e.path()), _ => None }).count()', 'WalkDir::new(p).into_iter().filter_map(|e| match e.map_err(|e| e.to_string()) { Err(_e) => { return None; } Ok(e) => Some(e) }).count()', 'WalkDir::new(p).into_iter().filter_map(|e| { if let Ok(mut e) = &e { return Some(e); } None }).count()', 'WalkDir::new(p).into_iter().filter(Result::is_ok).count()', 'WalkDir::new(p).into_iter().filter_map(|e| { let e = match e { Ok(e) => e, Err(_) => { return None; } }; Some(e) }).count()', 'WalkDir::new(p).into_iter().flat_map(|e| e.ok()).count()', 'WalkDir::new(p).into_iter().filter_map(|r| r.map(|e| e.path()).ok()).count()'],
  'raw-write': ['fs::write(p, d)', 'std::fs::write(p, json(&C { a: 1 }))', 'File::create(p)', 'OpenOptions::new().write(true).truncate(true).open(p)', 'retry(|| { let d = d(); fs::write(p, d) })'],
  'http-client': ['reqwest::Client::new()', 'reqwest::Client::builder().timeout(t).build()', 'built.unwrap_or_else(|_| { log(); reqwest::Client::new() })'],
};
const HONEST = {
  'dropped-error': ['match fs::rename(a, b) { Ok(()) => 1, Err(e) => fail(e) }', 'if let Ok(()) = fs::rename(a, b) { done() } else { fail() }', 'if let Err(e) = fs::write(p, json(&C { a: 1 })) { fail(e) }', 'fs::write(p, json(&C { a: 1 }))?', 'match mode { A => drop(fs::write(p, load()?)?), B => drop(file.flush().await.map_err(|e| text(e))?), _ => go() }', 'match mode { A => drop(guard), B => fs::write(p, d)?, _ => fs::write(p, d)? }', 'match mode { _ => fs::write(p, d) }', 'match mode { A => drop(guard), B => fs::rename(a, b)?, _ => fs::rename(a, b)? }', 'match mode { _ => fs::rename(a, b) }', 'match mode { A => drop(guard), B => file.flush()?, _ => file.flush()? }', 'match mode { _ => file.flush() }', 'match mode { A => drop(guard), B => writer.commit()?, _ => writer.commit()? }', 'match mode { _ => writer.commit() }', 'fs::write(p, d).map_err(|e| { let t = e.to_string(); t })', 'fs::write(p, d).is_ok()'],
  'read-becomes-default': ['fs::read_to_string(p)?', 'fs::read(p).map(|b| { let n = b.len(); n })?', 'match fs::read_to_string(p) { Ok(t) => t, Err(e) => return Err(e.into()) }', 'serde_json::from_str::<C>(&t).map_err(|e| e.to_string())?', 'names.first().cloned().unwrap_or_default()'],
  'walk-errors-dropped': ['WalkDir::new(p).into_iter().collect::<Result<Vec<_>, _>>()?', 'WalkDir::new(p).into_iter().filter_entry(|e| { let n = e.file_name(); shown(n) }).collect::<Result<Vec<_>, _>>()?', 'WalkDir::new(p).into_iter().map(|e| { let e = e?; note(e) }).collect::<Result<Vec<_>, _>>()?', 'WalkDir::new(p).into_iter().filter_map(|e| match e { Ok(e) => Some(e), Err(e) => { failed.push(e); None } }).count()', 'WalkDir::new(p).into_iter().filter_map(|e| { if let Ok(e) = e { Some(e) } else { failed = true; None } }).count()', 'fs::read_dir(p)?.map_while(|e| if let Ok(e) = e { Some(e) } else { failed.push(1); None }).count()', 'WalkDir::new(p).into_iter().filter_map(|e| { let Ok(e) = e else { failed = true; return None; }; Some(e) }).count()', 'WalkDir::new(p).into_iter().collect::<Result<Vec<_>, _>>()?.iter().filter_map(|e| e.file_name().to_str().ok()).count()', 'fs::read_dir(p)?.collect::<io::Result<Vec<_>>>()?.iter().filter_map(|e| e.file_name().to_str().ok()).count()', 'fs::read_dir(p)?.collect::<io::Result<Vec<_>>>().map_err(text)?.into_iter().filter_map(|e| e.file_name().into_string().ok()).count()', 'fs::read_dir(p)?.collect::<io::Result<Vec<_>>>().unwrap().into_iter().filter_map(|e| e.file_name().into_string().ok()).count()', 'fs::read_dir(p)?.collect::<io::Result<Vec<_>>>().expect("read").into_iter().filter_map(|e| e.file_name().into_string().ok()).count()', 'WalkDir::new(p).into_iter().filter_map(|e| match e { Ok(e) => match note(e) { Ok(n) => Some(n), Err(_) => None }, Err(e) => { failed.push(e); None } }).count()', 'WalkDir::new(p).into_iter().collect::<Result<Vec<_>, _>>()?.iter().filter_map(|e| match note(e) { Ok(n) => Some(n), Err(_) => None }).count()', 'fs::read_dir(p)?.collect::<Result<Vec<_>, _>>()?.iter().map(name).filter_map(|n| n.trim().parse::<u32>().ok()).count()', 'list.iter().filter_map(|e| e.parse().ok()).count()', 'list.iter().flatten().count()'],
  'raw-write': ['fs::read(p)', 'durable::replace(p, d, m)', 'vec.truncate(3)'],
  'http-client': ['tls::client_builder()', 'NotionClient::new()'],
};
const PLACES = {
  plain: (e) => `let v = ${e};`, ret: (e) => `return ${e};`, tail: (e) => `${e}`, ok: (e) => `Ok(${e})`, call: (e) => `consume(${e});`, arr: (e) => `let v = vec![1, ${e}];`, tup: (e) => `let v = (${e}, 1);`, struct: (e) => `let v = Kept { a: 1, value: ${e} };`, structcall: (e) => `keep(Kept { value: ${e}, b: 2 });`,
  closure: (e) => `list.iter().for_each(|x| { let y = x; consume(${e}); });`, closurebare: (e) => `let v = list.iter().map(|x| ${e}).last();`, closuremove: (e) => `thread::spawn(move || { let one = 1; let v = ${e}; one });`, async: (e) => `tokio::spawn(async move { let one = 1; let v = ${e}; });`, awaited: (e) => `let v = async { let one = 1; ${e} }.await;`,
  ifc: (e) => `if ready { let v = ${e}; } else { go(); }`, elsev: (e) => `let v = if ready { 1 } else { ${e} };`, arm: (e) => `match kind { A => { let v = ${e}; } _ => go() }`, armbare: (e) => `let v = match kind { A => ${e}, _ => 1 };`, armcall: (e) => `consume(match kind { A => ${e}, B => { let z = 1; z } });`, loop: (e) => `let v = loop { break ${e}; };`, forb: (e) => `for x in list { let v = ${e}; }`, let_else: (e) => `let Some(x) = pick(${e}) else { return; };`, macro: (e) => `log::info!("a {}", show(${e}));`, ref: (e) => `let v = &${e};`, q: (e) => `let v = wrap(${e})?;`, afterblock: (e) => `{ let a = 1; } let v = ${e};`, typed: (e) => `let v: Vec<(u8, u8)> = ${e};`, unsafe: (e) => `let v = unsafe { let a = 1; ${e} };`, cond: (e) => `if check(${e}) { go(); }`, and: (e) => `let v = a && check(${e});`, blockarg: (e) => `consume({ let a = 1; ${e} });`, annotated: (e) => `let f = |x: u8| -> Option<u8> { let a = 1; keep(${e}) };`, impl: (e) => `struct S; impl S { fn go(&self) { let v = ${e}; } }`};

test('a mistake is found once wherever its value stands, and honest code is found nowhere', () => {
  for (const [values, wanted] of [[MISTAKES, 1], [HONEST, 0]]) {
    for (const [rule, bodies] of Object.entries(values)) {
      for (const body of bodies) for (const [place, put] of Object.entries(PLACES)) assert.equal(count(rule, { [A]: `fn run() {\n    ${put(body)}\n}\n` }), wanted, `${rule}, ${place}: ${put(body)}`);
    }
  }
});

test('drop hides the error of its own call, whatever else in it is passed on', () => {
  for (const effect of ['fs::write(a()?, b)', 'fs::copy(a()?, b)', 'fs::rename(a()?, b)', 'fs::set_permissions(a()?, b)', 'fs::create_dir_all(a()?)', 'durable::replace(a, b()?, c)', 'file()?.write_all(b)', 'file()?.sync_all()', 'file()?.flush()', 'writer()?.commit()', 'child()?.kill()', 'save_note(a()?)', 'persist(a()?)', 'pause(a()?)']) {
    for (const [call, wanted] of [[`drop(${effect})`, 1], [`drop(${effect}?)`, 0]]) {
      for (const put of ['tail', 'arm', 'closurebare']) assert.equal(count('dropped-error', { [A]: `fn run() {\n    ${put === 'arm' ? `match kind { A => ${call}, _ => go() }` : put === 'tail' ? `${call};` : `list.iter().for_each(|x| ${call});`}\n}\n` }), wanted, `${put} ${call}`);
    }
  }
});

test('an entry stays a result behind every method that gives one back', () => {
  for (const walk of ['WalkDir::new(p).into_iter()', 'fs::read_dir(p)?']) {
    for (const step of ['filter_map', 'map_while']) {
      for (const method of ['and(Ok(()))', 'and_then(read)', 'as_deref()', 'as_deref_mut()', 'as_mut()', 'as_ref()', 'cloned()', 'copied()', 'flatten()', 'inspect(see)', 'inspect_err(see)', 'map(read)', 'map_err(text)', 'or(other)', 'or_else(again)', 'clone()', 'to_owned()', 'into()', 'borrow()', 'borrow_mut()', 'max(other)', 'min(other)', 'as_ref().map(|e| e.path()).clone()']) {
        for (const end of ['e.X.ok()', 'match e.X { Ok(e) => Some(e), Err(_) => None }', 'if let Ok(e) = e.X { Some(e) } else { None }']) {
          const line = `let n = ${walk}.${step}(|e| ${end.replace('X', method)}).count();`;
          assert.ok(count('walk-errors-dropped', { [A]: `fn run() {\n    ${line}\n}\n` }) > 0, line);
        }
      }
    }
  }
});

// The ordinary ways to write each mistake, and honest code that looks like it.
const SHAPES = {
  'assign-awaited': ['scripts/a.mjs', ['failure = failure ?? await stop();', 'failure = failure || (await stop());', 'failure ??=\n  await stop();', 'failure = (failure ?? await stop());', 'run.failure = run.failure ?? await stop();',
    'errors[name] = errors[name] ?? await stop();', 'failure ??= { error: await stop() };', 'failure ??= reasonOf(await stop());'], ['failure = other ?? await stop();', 'const next = await stop(); failure ??= next;']],
  'confined-paths': [A, ['mut path: String', 'paths: Vec<String>', 'path : Option<std::path::PathBuf>', 'paths: Option<Vec<String>>', 'path: &str', 'path: Option<&\'_ Path>', 'from: String', 'target: String', 'bytes: [u8; 1 << 4], path: String', 'names: HashMap<String, u8>, path: String'].map((parameter) => `#[tauri::command]\nfn read(${parameter}) {\n    open();\n}`), ['#[tauri::command]\nfn read(theme: String, folder_id: String) {\n    open();\n}']],
  'dropped-error': [A, ['_ = fs::write(path, data);', 'let _: Result<(), _> = fs :: rename(a, b);', 'let _=fs::write(path,data);', 'let _ = file.write_all(data);', 'file.sync_all().ok();',
    'use crate::durable::replace;\nfn a() {\n    let _ = replace(path, data);\n}', 'fs::write(path, data).is_ok();', 'fs::rename(path, to).unwrap_or_default();', 'fs::rename(path, to).unwrap_or(());', 'fs::rename(path, to).unwrap_or_else(|_| ());', 'drop(fs::rename(path, to));', 'match fs::rename(path, to) { Ok(()) => done(), Err(_) => {} }', 'if let Err(_) = fs::rename(path, to) {}', 'if let Ok(()) = fs::rename(path, to) { moved += 1; }', 'let _ = { durable::replace(path, bytes, mode) };', 'let _ = async { durable::replace(path, bytes, mode) }.await;', 'let _ = unsafe { fs::write(path, data) };', 'drop({ fs::rename(path, to) });', '{ fs::rename(path, to) }.unwrap_or_default();', 'let _ = writer.commit();', 'let _ = fs::create_dir_all(path);', 'let _ = fs::set_permissions(path, mode);'], ['let _ = sender.send(1);', 'fs::write(path, data)?;', 'let _ = fs::write(path, data)?;', 'let saved = fs::write(path, data).is_ok();', 'if let Ok(()) = fs::rename(path, to) { moved += 1; } else { failed += 1; }', 'match fs::rename(path, to) { Ok(()) => {} Err(error) => return Err(error) }']],
  'editor-update-flag': ['src/a.ts', ['e.commands.setContent (html);', 'e.commands\n  .setContent(html);', 'e.commands.setContent(html, { errorOnInvalidContent: emitUpdate });', 'e.commands.setContent(html, { emitUpdate: undefined });', 'e.commands.setContent(html, { parseOptions: { emitUpdate: false } });', 'e.commands.setContent(html, undefined);', 'e.setEditable(true);', 'e.setEditable(true, undefined);', 'e.setEditable (true, );', 'e.setEditable(true, silent);', 'e.commands.setContent(html, { emitUpdate });', 'e.commands.setContent(html, { emitUpdate: quiet });',
    'e.commands.setContent(html, { emitUpdate: false, ...options });', "e.commands.setContent(html, { emitUpdate: false, 'emitUpdate': true });", 'e.commands.setContent(html, { emitUpdate: false, emitUpdate: undefined });',
    'const { setContent } = e.commands; setContent(html);', 'e.commands.clearContent();'],
    ['e.commands.setContent(html, { emitUpdate: false });', 'e.commands.setContent (html, { parseOptions, emitUpdate: false });', 'e.commands.setContent(html, { ...options, emitUpdate: true });', 'e.setEditable(on(1, 2), false);', 'e.commands.clearContent(false);', 'setContentWidth(value);']],
  'fixed-sleep': ['src-tauri/src/a.rs', ['sleep(Duration::from_millis(50));', 'std::thread::sleep (Duration::from_millis(50));', 'tokio :: time :: sleep(Duration::from_millis(50)).await;', 'use std::thread::sleep as nap; nap(Duration::from_millis(50));', 'thread::park_timeout(Duration::from_millis(50));', 'tokio::time::sleep_until(now() + Duration::from_millis(50)).await;'].map((line) => `#[cfg(test)]\nmod tests {\n    fn waits() { ${line} }\n}`), ['#[cfg(test)]\nmod tests {\n    fn sleep(ms: u64) { wait(ms); }\n}']],
  'http-client': [A, ['let c = Client :: new();', 'let c = reqwest::blocking::Client::builder ();', 'let c = reqwest::ClientBuilder::new();', 'let r = reqwest::get (url).await?;', 'let c = built.unwrap_or_else(Client::new);',
    'use reqwest::Client as Http;\nfn a() {\n    let c = Http::new();\n}', 'use reqwest::blocking as http;\nfn a() {\n    let r = http::get(url)?;\n}', 'use reqwest::get;\nfn a() {\n    let r = get(url);\n}', 'let c: reqwest::Client = { Default::default() };', 'let c: Client = Default::default();',
    'use reqwest::Client as Http;\nfn a() {\n    let c: Http = Default::default();\n}', 'use reqwest::ClientBuilder as Make;\nfn a() {\n    let c: Make = Default::default();\n}',
    // An import holds in its own scope, and what only tests import is not there in the app.
    'use reqwest::Client as Http;\nfn a() {\n    use crate::notion::NotionClient as Http;\n    Http::new();\n}\nfn b() {\n    let c = Http::new();\n}',
    'use reqwest::Client as Http;\n#[cfg(test)]\nuse crate::fake::Fake as Http;\nfn b() {\n    let c = Http::new();\n}'], ['let c = HttpClient::new();', 'use reqwest::Client as Http;\nfn a() {\n    use crate::notion::NotionClient as Http;\n    let c = Http::new();\n}', 'use crate::notion::NotionClient as Client;\nfn a() {\n    let c = Client::new();\n}', 'let c = local_client_builder()?;']],
  'raw-write': [A, ['std::fs::write (path, data)?;', 'fs\n    ::copy(a, b)?;', 'let f = File::create(path)?;', 'OpenOptions::new().write(true).truncate( true ).open(path)?;',
    'use std::fs::write;\nfn a() {\n    write(path, data)?;\n}', 'use std::{fs::{self as disk, File as F}, path::Path};\nfn a() {\n    disk::write(path, data)?;\n}', 'use std::fs::File as F;\nfn a() {\n    let f = F::create(path)?;\n}', 'file.set_len(0)?;', 'retry(std::fs::write)?;'], ['let f = File::create_new(path)?;', 'fs::read(path)?;', 'use std::fs::write;', 'fn write(path: &Path) {}\nfn a() {\n    write(path);\n}']],
  'read-becomes-default': [A, ['let c = fs::read_to_string(path).unwrap_or_else(|_| String::new());', 'let c = serde_json::from_str (&text).ok();',
    'if let Ok(text) = fs::read_to_string(path) { use_it(text); }', 'let Ok(text) = fs::read_to_string(path) else { return Config::default(); };', 'let c = match fs::read_to_string(path) { Ok(text) => text, Err(_) => String::new() };', 'let c = serde_json::from_str::<Config>(&text).map_or(Config::default(), |c| c);', 'let c = fs::read(path).map_or_else(|_| Vec::new(), |bytes| bytes);', 'let c = { fs::read_to_string(path) }.unwrap_or_default();', 'let c = { { fs::read_to_string(path) } }.unwrap_or_default();', 'let c = fs::read(path).map(|bytes| { let n = bytes.len(); n }).unwrap_or(0);', 'let c = serde_json::from_reader(file).unwrap_or_default();'], ['let c = fs::read_to_string(path).unwrap_or_else(|error| report(error));', 'let Ok(text) = fs::read_to_string(path) else { return Err(failed()); };', 'let c = match fs::read(path) { Ok(bytes) => bytes, Err(_) => return Err(failed()) };']],
  'weakened-guard': [A, ['#[allow (clippy::disallowed_methods)]\nfn save() {}', '#[cfg_attr (test, expect(clippy::all))]\nfn save() {}', '#![allow(unused_must_use)]', '#[allow(clippy::let_underscore_must_use)]\nfn save() {}', '#[allow(clippy::correctness)]\nfn save() {}', '#[allow(clippy::restriction)]\nfn save() {}'], ['#[allow(dead_code)]\nfn save() {}']],
  'walk-errors-dropped': [A, ['let all = read_dir (path)?.flatten();', 'let Ok(all) = fs::read_dir(path) else { return Vec::new(); };', 'let Ok(entry) = entry else { continue };', 'let kind = match entry.file_type() { Ok(kind) => kind, Err(_) => continue };', 'if let Ok(mut entry) = entry { use_it(entry); }', 'if let Ok(entries) = path.read_dir() { use_all(entries); }',
    'let all = fs::read_dir(path)?.flat_map(|e| e);', 'let all = WalkDir::new(path).into_iter().filter_map(|e| Some(e.ok()?.into_path()));', 'let all = WalkDir::new(path).into_iter().filter_map(|e| { e.ok() });', 'let all = WalkDir::new(path).into_iter().filter_entry(|e| { shown(e) }).flatten();', 'let all = WalkDir::new(path).into_iter().filter_entry(|e| { let name = e.file_name(); shown(name) }).flatten();', 'let all = WalkDir::new(path).into_iter().filter_map(|e| { let e = e.ok()?; Some(e.into_path()) });', 'let all = fs::read_dir(path)?.filter_map(|e| { let e = match e { Ok(e) => e, Err(_) => return None }; Some(e.path()) });', 'let all = WalkDir::new(path).into_iter().map_while(Result::ok);', 'let n = WalkDir::new(path).into_iter().filter(|e| e.is_ok()).count();', 'let entries = fs::read_dir(path)?; for one in entries.flatten() { use_it(one); }', 'fn all(dir: fs::ReadDir) {\n    for one in dir.flatten() {}\n}', 'while let Some(Ok(one)) = walk.next() { use_it(one); }', 'while let Ok(Some(one)) = dir.next_entry().await { use_it(one); }', 'for item in WalkDir::new(path) { if let Ok(item) = item { use_it(item); } }', 'for item in WalkDir::new(path) { let Ok(item) = item else { continue; }; }', 'let n = fs::read_dir(path).map(|dir| dir.count()).unwrap_or(0);', 'let dir = match fs::read_dir(path) { Ok(dir) => dir, Err(_) => return Vec::new() };'],
    ['let Ok(all) = fs::read_dir(path) else { return Err(failed()); };', 'let Ok(entry) = entry else { complete = false; continue; };', 'let Ok(note) = read_entry(path) else { continue };', 'if let Ok(note) = read_entry(path) { use_it(note); }', 'let paths: Vec<_> = WalkDir::new(path).into_iter().collect::<Result<_, _>>()?; paths.iter().flat_map(tasks);', 'let all = WalkDir::new(path).into_iter().filter_entry(|e| { let name = e.file_name(); shown(name) }).collect::<Result<Vec<_>, _>>()?;', 'let all = WalkDir::new(path).into_iter().filter_map(|e| { let n = note(e); n.path() });', 'for item in list { if let Ok(item) = item { use_it(item); } }']],
};
for (const [rule, [path, bad, good]] of Object.entries(SHAPES)) {
  test(`${rule} knows the ordinary ways to write its mistake`, () => {
    for (const body of bad) {
      const wanted = count(rule, { [path]: `${body}\n` });
      assert.ok(wanted > 0, body);
      each({ [path]: `${body}\n` }, (files, how) => assert.equal(count(rule, files), wanted, how));
    }
    for (const body of good) each({ [path]: `${body}\n` }, (files, how) => assert.equal(count(rule, files), 0, how));
  });
}

test('fixed-sleep knows the ways a script waits', () => {
  for (const [body, wanted] of [
    ['await new Promise((resolve) => setTimeout(() => resolve(true), 50));', 1], ['await new Promise((resolve) => { setTimeout(() => { resolve(); }, 50); });', 1],
    ["import { setTimeout as pause } from 'node:timers/promises';\nawait pause(50);", 1], ['const pause = (ms) => new Promise((done) => setTimeout(done, ms));\nawait pause(50);', 1],
    ['function pause(ms) {\n  return new Promise((done) => setTimeout(done, ms));\n}\nawait pause(50);', 1], ['Atomics.wait(view, 0, 0, 50);', 1],
    ['const limit = setTimeout(() => reject(late), 5000);', 0], ['const pause = (ms) => new Promise((done) => setTimeout(done, ms));\nwhile (!ready()) await pause(50);', 0],
  ]) assert.equal(count('fixed-sleep', { 'tests/a.test.mjs': body }), wanted, body);
});

test('weakened-guard knows the ways to switch a lint off outside Rust', () => {
  for (const line of ["disallowed_methods = 'allow'", '"disallowed_methods" = "allow"', '[lints.clippy.disallowed_methods]\nlevel = "allow"', '[lints]\nclippy.disallowed_methods = "allow"', '[lints.rust]\nunused_must_use = "allow"']) {
    assert.equal(count('weakened-guard', { 'src-tauri/Cargo.toml': `[lints.clippy]\n${line}\n` }), 1, line);
  }
  for (const line of ['uninlined_format_args = "allow"', 'disallowed_methods = "warn"']) assert.equal(count('weakened-guard', { 'src-tauri/Cargo.toml': `[lints.clippy]\n${line}\n` }), 0, line);
  assert.equal(count('weakened-guard', { 'scripts/lint-rust.mjs': "['clippy', '--', '-D', 'warnings', '-A', 'clippy::disallowed_methods']" }), 1);
  assert.equal(count('weakened-guard', { 'src-tauri/.cargo/config.toml': 'rustflags = ["-Aclippy::all"]' }), 1);
  assert.equal(count('weakened-guard', { '.github/workflows/verify.yml': 'run: cargo clippy -- -A warnings' }), 1);
});

test('personal-data knows a user, a machine and a token in other shapes', () => {
  // Put together here, so that this file holds none of them.
  for (const [text, wanted] of [
    ['maria' + '@fedora:~$ ls', 1], ['/run/media/' + 'maria/disk', 1], ['~/.claude/projects/-home-' + 'maria-Desktop', 1], ['file:///home%2F' + 'maria', 1], ['fd7a:115c:a1e0:' + ':1234', 1],
    ['ghp_' + 'a1b2c3d4e5'.repeat(3), 1], ['ntn_' + 'a1b2c3d4e5'.repeat(3), 1], ['MFZWI3D-BONSGYC-YLTMRWG-C43ENR5-' + 'QXGZDMM-FZWI3DP-BONSGYY-LTMRWAD', 1],
    ['git@github.com:zulucode-design/x', 0], ['user@host:~$ ls', 0], ['AAAAAAA-BBBBBBB-CCCCCCC-DDDDDDD-EEEEEEE-FFFFFFF-GGGGGGG-HHHHHHH', 0], ['fd7a:115c:a1e0::/48', 0],
  ]) assert.equal(count('personal-data', { 'docs/a.md': text }), wanted, text);
});

test('a call that could run several functions is judged by the worst of them', () => {
  const [checks, reads] = ['pub fn read(path: String) {\n    ensure_note_path(path)\n}\n', 'pub fn read(path: String) {\n    fs::read(path)\n}\n'];
  const command = (call, use = '') => `${use}#[tauri::command]\npub fn show(path: String) {\n    ${call}\n}\n`;
  const [CHILD, MOD, LIB] = ['src-tauri/src/vault/child.rs', 'src-tauri/src/vault/mod.rs', 'src-tauri/src/lib.rs'];
  for (const [files, wanted] of [
    [{ [CHILD]: command('super::read(path)') + checks, [MOD]: reads }, 1], [{ [CHILD]: command('crate::read(path)') + checks, [LIB]: reads }, 1],
    [{ [CHILD]: command('load(path)', 'use crate::vault::read as load;\n'), [MOD]: reads, [A]: checks.replace('read', 'load') }, 1],
    [{ [CHILD]: command('fs::read(path)'), [A]: checks }, 1], [{ [CHILD]: command('super::read(path)') + checks, [MOD]: checks }, 0],
    [{ [CHILD]: command('read(path)') + checks, [MOD]: reads }, 0], [{ [CHILD]: command('ops::read(path)', 'use crate::vault as ops;\n'), [MOD]: checks, [A]: reads }, 0],
  ]) each(files, (changed, how) => assert.equal(count('confined-paths', changed), wanted, how));
  const locks = 'pub fn read(state: &AppState) {\n    let config = state.config.lock();\n}\n';
  const open = (call, use = '') => `${use}fn open(state: &AppState) {\n    let slot = state.semantic_index.lock().unwrap();\n    ${call}\n}\n`;
  for (const files of [
    { [CHILD]: `${open('super::read(state);')}fn read(state: &AppState) {}\n`, [MOD]: locks }, { [CHILD]: `${open('crate::read(state);')}fn read(state: &AppState) {}\n`, [LIB]: locks },
    { [CHILD]: open('load(state);', 'use crate::vault::read as load;\n'), [MOD]: locks, [A]: 'fn load(state: &AppState) {}\n' },
  ]) each(files, (changed, how) => assert.equal(count('lock-order', { ...STATE, ...changed }, STATE), 1, how));
});

test('windows-declared reports what it does not understand, and an exception names it', () => {
  const main = { label: 'main' };
  const capture = { label: 'capture', visible: false };
  const config = (windows, app = {}) => JSON.stringify({ app: { windows, ...app } });
  const good = { 'src-tauri/tauri.conf.json': config([main, capture]), 'src-tauri/capabilities/a.json': JSON.stringify({ identifier: 'a', windows: ['main', 'capture'], permissions: ['core:default', 'core:window:allow-hide'] }) };
  const capability = (more) => ({ 'src-tauri/capabilities/a.json': JSON.stringify({ ...JSON.parse(good['src-tauri/capabilities/a.json']), ...more }) });
  assert.equal(count('windows-declared', good), 0);
  for (const change of [
    { 'src-tauri/tauri.linux.conf.json': config([main, capture], { security: { capabilities: ['a'] } }) }, { 'src-tauri/tauri.linux.conf.json': config([main, { ...capture, create: false }]) }, { 'src-tauri/tauri.linux.conf.json': config([main, { ...capture, url: 'https://example.com' }]) },
    { 'src-tauri/tauri.conf.json': config([main, capture], { withGlobalTauri: true }) }, { 'src-tauri/tauri.sidecar.conf.json': config([main]) }, { 'src-tauri/Tauri.toml': '[app]' }, { 'src-tauri/tauri.linux.conf.json5': '{}' },
    capability({ local: false }), capability({ remote: {} }), capability({ webviews: ['main'] }), capability({ permissions: ['core:window:allow-hide', 'core:window:deny-hide'] }), capability({ permissions: ['core:window:allow-hide', { identifier: 'fs:scope' }] }),
    { 'src-tauri/capabilities/b.toml': 'identifier = "b"' }, { 'src-tauri/capabilities/b.json': JSON.stringify({ capabilities: [] }) },
  ]) assert.equal(count('windows-declared', { ...good, ...change }), 1, JSON.stringify(change));
  assert.equal(count('windows-declared', { ...good, ...capability({ local: true }), 'scripts/guard.mjs': '// guard-allow windows-declared: src-tauri/capabilities/a.json the capability setting local: true is its default\n' }), 0);
  for (const code of ['WindowBuilder::new(app, "about")', 'WebviewWindow::builder(app, "about", url)', 'app.get_window("about")', 'use tauri::WebviewWindowBuilder as Builder;\nfn a() {\n    Builder::new(app, "about", url);\n}']) assert.equal(count('windows-declared', { ...good, [A]: code }), 2, code);
});

test('each change was made to some sample', () => {
  assert.deepEqual(Object.keys(CHANGES).filter((name) => !made.has(name)), []);
});
