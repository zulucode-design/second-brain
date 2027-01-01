// Rust keeps tests inside the source files, so taking a fix out of a file must leave its tests in.
import { closing, functionParts, isTestOnly, lineAt, maskRust, testRanges } from '../guard/source.mjs';

/**
 * Whether only test builds compile a file. `read` gives the text of a file of the same commit, or undefined. A file says
 * so itself now. In commits from before that rule only the `mod` lines in its parent files do, and then all of them must:
 * one for the shipped app, beside one for tests, ships the file.
 */
export function isTestFile(path, read) {
  const text = read(path);
  if (text !== undefined && isTestOnly(path, maskRust(path, text))) return true;
  const [, folder, name] = path.match(/^(.*?)\/?([^/]+?)(?:\/mod)?\.rs$/) ?? [];
  // The crate's root has no parent, and the folder of a module lies beside its file.
  if (!folder?.startsWith('src-tauri/src') || (folder === 'src-tauri/src' && ['lib', 'main'].includes(name))) return false;
  const parents = folder === 'src-tauri/src' ? ['lib', 'main'].map((root) => `${folder}/${root}.rs`) : [`${folder}.rs`, `${folder}/mod.rs`];
  const declared = parents.flatMap((parent) => {
    const code = maskRust(parent, read(parent) ?? '');
    const ranges = testRanges(parent, code);
    return [...code.matchAll(new RegExp(`\\bmod\\s+(?:r#)?${name}\\s*;`, 'g'))].map(({ index }) => ranges.some(([start, end]) => start <= index && index < end) || isTestFile(parent, read));
  });
  return declared.length > 0 && declared.every(Boolean);
}

/** The text with `#[cfg(test)]` before each `mod` line whose file says it is a test, so that the line stays with the tests. */
export function markTestModules(path, text, read) {
  const folder = path.replace(/(?:\/(?:lib|main|mod))?\.rs$/, '');
  const isTest = (name) => [`${folder}/${name}.rs`, `${folder}/${name}/mod.rs`].some((child) => isTestOnly(child, maskRust(child, read(child) ?? '')));
  // Found in the masked code, so that a string or a comment that looks like such a line stays as it is.
  const lines = [...maskRust(path, text).matchAll(/^([ \t]*)(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;/gm)].filter(([, , name]) => isTest(name));
  return lines.reverse().reduce((rest, { 1: space, index }) => `${rest.slice(0, index + space.length)}#[cfg(test)] ${rest.slice(index + space.length)}`, text);
}

const depthAt = (code, offset) => (code.slice(0, offset).match(/\{/g)?.length ?? 0) - (code.slice(0, offset).match(/\}/g)?.length ?? 0);

/** The line, counted from 0, whose brace opens the block that holds `offset`. */
function holder(code, offset) {
  let depth = 0;
  for (let at = offset - 1; at >= 0; at -= 1) {
    if (code[at] === '}') depth += 1;
    else if (code[at] === '{' && (depth -= 1) < 0) return lineAt(code, at) - 1;
  }
  return -1;
}

/**
 * A file as its lines: `tests` are the test items at the top level, and `body` is the rest. In `body`
 * a line that only test builds compile, such as a hook inside a function, names its `holder` line. A line with both
 * test code and shipped code is refused, since either half would go where the other belongs.
 */
export function split(path, text) {
  const code = maskRust(path, text);
  const ranges = testRanges(path, code).map(([start, end]) => ({ start, end, top: depthAt(code, start) === 0, holder: holder(code, start) }));
  const [body, tests] = [[], []];
  let offset = 0;
  for (const [number, line] of text.split('\n').entries()) {
    const first = offset + Math.max(0, line.search(/\S/));
    const range = ranges.find(({ start, end }) => start <= first && first < end);
    const [here, last] = [offset, offset + line.length];
    if (ranges.some(({ start, end }) => start < last && here < end)) {
      // The comma or semicolon that ends a test item is not shipped code.
      const shipped = [...code.slice(here, last).matchAll(/[^\s,;]/g)].map(({ index }) => here + index).filter((at) => !ranges.some(({ start, end }) => start <= at && at < end));
      const tested = code.slice(here, last).replace(/[\s,;]/g, '').length > shipped.length;
      if (shipped.length && tested) throw cannot(path, `its line ${number + 1} has both test code and shipped code`);
    }
    if (range?.top) tests.push(line);
    else body.push({ line, number, holder: range?.holder });
    offset += line.length + 1;
  }
  return { body, tests };
}

const tagged = (body) => body.map(({ line, holder: inTest }) => `${inTest === undefined ? 'P' : 'T'}${line}\n`).join('');

/** The items at the top level of a file's body, each with its text and the name or header it is known by. */
function topItems(path, text) {
  const code = maskRust(path, text);
  const items = [];
  for (let at = code.search(/\S/), start = at; start >= 0 && at < code.length; ) {
    const [, keyword] = code.slice(start).match(/^(?:#!?\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:(?:default|async|unsafe|const|extern)\s+(?=(?:async|unsafe|extern|fn|impl|trait)\b))*(\w+)/) ?? [];
    // A value may hold braces, so only the semicolon ends it.
    const stop = ['const', 'static', 'type', 'use'].includes(keyword) ? /;/ : /[;{]/;
    while (at < code.length && !stop.test(code[at])) at = /[([{]/.test(code[at]) ? closing(code, at) : at + 1;
    at = code[at] === '{' ? closing(code, at) : at + 1;
    const head = code.slice(start, at);
    const name = keyword === 'impl' ? head.slice(0, head.indexOf('{')).replace(/\s+/g, ' ') : head.match(new RegExp(`\\b${keyword}!?\\s+(\\w+)`))?.[1];
    items.push({ keyword, name, text: text.slice(start, at) });
    const next = code.slice(at).search(/\S/);
    start = at = next < 0 ? -1 : at + next;
    if (next < 0) break;
  }
  return items;
}

const ADDED = '// fix-proof: what the fix added';
const cannot = (path, why) => Object.assign(new Error(`the fix cannot be taken out of ${path}, because ${why}`), { kind: 'covered' });

/** The items of `now` that `old` has not, as text: what is new by name, what is written for a new type, and new imports. */
function addedItems(path, now, old) {
  const [after, before] = [topItems(path, bodyOf(path, now)), topItems(path, bodyOf(path, old))];
  const leaves = (text) => [...text.matchAll(/(\w+)\s*(?=[,};])/g)].map((match) => match[1]);
  const imported = new Set(before.filter(({ keyword }) => keyword === 'use').flatMap(({ text }) => leaves(text)));
  const known = new Set(before.map(({ name }) => name));
  const fresh = after.filter(({ keyword, name }) => name && !['use', 'impl'].includes(keyword) && !known.has(name) && !imported.has(name));
  const names = new RegExp(`\\b(?:${fresh.map(({ name }) => name).join('|') || '(?!)'})\\b`);
  return after.flatMap((item) => {
    if (fresh.includes(item) || (item.keyword === 'impl' && names.test(item.name))) return [item.text];
    const wanted = item.keyword === 'use' ? leaves(item.text).filter((name) => !imported.has(name)) : [];
    if (!wanted.length) return [];
    return [leaves(item.text).filter((name) => imported.has(name)).reduce((text, name) => text.replace(new RegExp(`(?:\\w+\\s+as\\s+)?\\b${name}\\s*(?:,|(?=\\}))`), ''), item.text)];
  });
}

/** Whether a line of `now`, counted from 0, is in a function whose name `old` has not. */
function inNewFunction(path, now, old) {
  const code = maskRust(path, now);
  const known = new Set([...maskRust(path, old).matchAll(/\bfn\s+(\w+)/g)].map((match) => match[1]));
  const functions = [...code.matchAll(/\bfn\s+(\w+)/g)].map((match) => ({ name: match[1], body: functionParts(code, match.index + match[0].length).body })).filter(({ body }) => body >= 0)
    .map(({ name, body }) => ({ name, first: lineAt(code, body) - 1, last: lineAt(code, closing(code, body) - 1) - 1 }));
  return (number) => functions.some(({ name, first, last }) => first <= number && number <= last && !known.has(name));
}

/**
 * The body of `now` with the shipped code of `old`. `diff` gives the hunks between two texts as
 * [oldStart, oldCount, newStart, newCount]. A test hook stays when the block that holds it was there before.
 * With `keepItems` the functions, types and other items that `now` added follow at its end, used by nothing old.
 * A hook between lines that the fix changed has no place in the old code, and neither has one in a block whose first line
 * it changed or added, unless the function is new. A wrong place, or none, could fail a test that proves nothing, so the
 * fix is refused.
 */
export function oldBody(path, now, old, diff, keepItems) {
  const [after, before] = [split(path, now).body, split(path, old).body];
  const hunks = diff(tagged(before), tagged(after));
  const added = new Set(hunks.flatMap(([, , start, count]) => after.slice(start, start + count).map(({ number }) => number)));
  const isNew = inNewFunction(path, now, old);
  const uncertain = () => cannot(path, 'it changed the lines around a test hook, and where the hook belongs in the old code is not certain');
  const lines = [];
  let from = 0;
  for (const [start, count, newStart, newCount] of hunks) {
    lines.push(...before.slice(from, start).map(({ line }) => line));
    const shipped = before.slice(start, start + count).filter((entry) => entry.holder === undefined).map(({ line }) => line);
    const arrived = after.slice(newStart, newStart + newCount);
    from = start + count;
    const isHook = ({ holder: inTest }) => inTest !== undefined && !added.has(inTest);
    if (arrived.some(({ holder: inTest, number }) => added.has(inTest) && !isNew(number))) throw uncertain();
    const isCode = (entry) => !isHook(entry) && entry.line.trim();
    const [first, last] = [arrived.findIndex(isCode), arrived.findLastIndex(isCode)];
    const hooks = (part) => part.filter(isHook).map(({ line }) => line);
    if (hooks(first < 0 ? arrived : arrived.slice(first, last)).length && shipped.some((line) => line.trim())) {
      throw uncertain();
    }
    lines.push(...hooks(arrived.slice(0, Math.max(first, 0))), ...shipped, ...hooks(arrived.slice(Math.max(first, 0))));
  }
  return [...lines, ...before.slice(from).map(({ line }) => line), ...(keepItems ? [ADDED, ...addedItems(path, now, old)] : [])].join('\n');
}

export const bodyOf = (path, text) => split(path, text).body.map(({ line }) => line).join('\n');

// The words that code needs to learn its line, however it spells the rest: the macros under their name or in an import,
// the place of a caller, a hook that is told of a panic, a trace, and the `line` that such a place or a log record has.
const OWN_LINE = /\b(?:line|column)\s*!|\buse\s[^;]*\b(?:line|column)\b|(?:::|\.)\s*(?:r#)?(?:line|column)\b|\b(?:caller|set_hook|update_hook|[Bb]acktrace)\b/;
// Code taken in by a path or under a name that a macro makes, which may lie anywhere and have any name.
const BY_PATH = /#\s*!?\s*\[[^\]]*\bpath\s*=|\binclude\s*!|\buse\s[^;]*\binclude\b|\bmod\s+(?:r#)?\$/;
export const takesByPath = (path, text) => /\b(?:path|include)\b|\$/.test(text) && BY_PATH.test(maskRust(path, text));
export const asksForLine = (path, text) => /\b(?:line|column|caller|set_hook|update_hook|[Bb]acktrace)\b/.test(text) && OWN_LINE.test(maskRust(path, text));

/**
 * The body with the tests of `text` after it. In Rust the place of an item says nothing, but for a macro: what stands
 * after it can call it, and gets the last one of its name. So a file with one outside its functions and modules is refused.
 * A macro that another macro defines needs no care, as rustc refuses a name that then has two meanings. Code that
 * asks for its own line is refused by `takeOut`, which sees every file.
 */
export function withTests(path, body, text) {
  const codes = [text, body].map((each) => maskRust(path, each));
  const placed = codes.some((code) => [...code.matchAll(/\bmacro_(?:rules|use)\b/g)].some(({ index }) => depthAt(code, index) === 0));
  if (placed) throw cannot(path, 'the file has a macro outside its functions and modules, and moving the tests could change which macro is called');
  return `${body}\n${split(path, text).tests.join('\n')}\n`;
}

/** Whether the line `number` of masked code, counted from 1, belongs to its tests. */
function inTests(path, code, number) {
  return testRanges(path, code).some(([start, end]) => lineAt(code, start) <= number && number <= lineAt(code, end - 1));
}

/** The tests of a file: their full names, as cargo prints them, and where each starts and ends. */
function testSpans(path, text) {
  const code = maskRust(path, text);
  const file = path.replace(/^src-tauri\/src\//, '').replace(/\.rs$/, '').split('/');
  if (['mod', 'lib', 'main'].includes(file.at(-1))) file.pop();
  const modules = [...code.matchAll(/\bmod\s+(\w+)\s*\{/g)].map((match) => ({ name: match[1], start: match.index, end: closing(code, match.index + match[0].length - 1) }));
  return [...code.matchAll(/#\[(?:tokio::)?test\b/g)].flatMap((match) => {
    const head = code.slice(match.index).match(/\bfn\s+(\w+)/);
    if (!head) return [];
    const end = closing(code, functionParts(code, match.index + head.index + head[0].length).body);
    const inside = modules.filter(({ start, end: last }) => start < match.index && match.index < last).map(({ name }) => name);
    return [{ name: [...file, ...inside, head[1]].join('::'), start: match.index, end }];
  });
}

/** The tests of a file: their full names and their text. */
export const testFunctions = (path, text) => new Map(testSpans(path, text).map(({ name, start, end }) => [name, text.slice(start, end)]));

/** A text without its tests, and without the space before each, so that another test changes nothing in it. */
function withoutTests(path, text) {
  const spans = testSpans(path, text);
  // One within another goes with it.
  const outer = spans.filter(({ start }) => !spans.some((other) => other.start < start && start < other.end));
  return outer.reverse().reduce((rest, { start, end }) => rest.slice(0, start).trimEnd() + rest.slice(end), text);
}

/** The names of the tests that differ between two texts of a file. */
export function changedTests(path, now, old) {
  const before = testFunctions(path, old);
  return [...testFunctions(path, now)].filter(([name, text]) => before.get(name) !== text).map(([name]) => name);
}

/** Stands for every test of the crate. */
export const CRATE = '*';

/**
 * The tests that may use what a file shares with them, when that differs between two texts of it: helpers, constants
 * and imports beside the tests, and hooks in the shipped code. `whole` says that all of the file is test code. Code
 * that no other file can reach serves the tests of its own file. Any other may serve every test: what is `pub`,
 * a macro, a trait of a type, a hook, and all of a file that has modules below it.
 */
export function sharingTests(path, now, old, whole) {
  const parts = (text) => {
    const { body, tests } = split(path, text);
    const beside = withoutTests(path, whole ? text : tests.join('\n'));
    return { beside, hooks: whole ? '' : body.filter(({ holder: inTest }) => inTest !== undefined).map(({ line }) => line).join('\n') };
  };
  const [after, before] = [parts(now), parts(old)];
  // To the letter, since a space can be part of a string. Other layout only makes more tests run.
  const same = (name) => after[name].trim() === before[name].trim();
  if (same('beside') && same('hooks')) return [];
  const reached = [after.beside, before.beside].some((text) => /\bpub\b|\bmacro_rules\b|\bimpl\b[^{;]*\bfor\b/.test(text)) || /^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*;/m.test(now);
  return reached || !same('hooks') ? [CRATE] : [...testFunctions(path, now).keys()];
}

const wipe = (text, start, end) => text.slice(0, start) + text.slice(start, end).replace(/[^\n]/g, ' ') + text.slice(end);

/** The errors of a failed build: the message, and the file under src-tauri and the line of each. */
export const buildErrors = (output) => [...output.matchAll(/^error(?:\[E\d+\])?: (.*)\n\s*--> (.+?):(\d+):\d+$/gm)]
  .map(([, message, path, line]) => ({ message, path: path.replaceAll('\\', '/'), line: Number(line) }));

/**
 * The file without the functions and imports that its build errors point to, or null when an error lies
 * outside the tests and what the fix added. `whole` says that the file is all tests. One test of a helper that a fix added would otherwise hide every other test of the file.
 */
export function withoutBroken(path, text, errors, whole) {
  const code = maskRust(path, text);
  const functions = [...code.matchAll(/(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?\bfn\s+\w+/g)].map((match) => ({ start: match.index, body: functionParts(code, match.index + match[0].length).body }))
    .filter(({ body }) => body >= 0).map(({ start, body }) => ({ start, end: closing(code, body) }));
  const imports = [...code.matchAll(/\buse\s[^;]*;/g)].map((match) => ({ start: match.index, end: match.index + match[0].length }));
  const starts = text.split('\n').reduce((all, line) => [...all, all.at(-1) + line.length + 1], [0]);
  const added = text.split('\n').indexOf(ADDED);
  let kept = text;
  for (const { message, line } of errors) {
    if (!whole && !inTests(path, code, line) && !(added >= 0 && line > added)) return null;
    const holds = ({ start, end }) => start < starts[line] && end > starts[line - 1];
    const item = imports.find(holds);
    const body = functions.find(holds);
    if (body) kept = wipe(kept, body.start, body.end);
    else if (item) {
      const names = [...message.matchAll(/`([\w:]+)`/g)].map((match) => match[1].split('::').at(-1));
      const old = kept.slice(item.start, item.end);
      const rest = old.includes('{') ? names.reduce((all, name) => all.replace(new RegExp(`\\b${name}\\b(?!::)(?: as \\w+)?\\s*,?`), (found) => found.replace(/[^\n]/g, ' ')), old) : wipe(old, 0, old.length);
      if (rest === old) return null;
      kept = kept.slice(0, item.start) + rest + kept.slice(item.end);
    } else return null;
  }
  return kept;
}

/** What `cargo test` printed, one entry for each test. `at` is where a failed test panicked, here or in a crate. */
export function readResults(output) {
  const words = { ok: 'passed', FAILED: 'failed', ignored: 'skipped' };
  return [...output.matchAll(/^test (\S+)(?: - should panic)? \.\.\. (ok|FAILED|ignored)/gm)].map(([, name, word]) => {
    const start = output.indexOf(`\n---- ${name} stdout ----\n`);
    const text = start < 0 ? '' : output.slice(start + 1).split(/\n(?=---- \S+ stdout ----\n|failures:\n)/)[0];
    const panics = [...text.matchAll(/^thread '([^']*)'(?: \(\d+\))? panicked at (.+?):(\d+):\d+:\n(.*(?:\n(?!note: |thread ').*)*)/gm)];
    const panic = panics.find(([, thread]) => thread === name) ?? panics[0];
    return {
      key: name, name, result: words[word],
      at: panic && `${panic[2].replaceAll('\\', '/').replace(/^.*\/registry\/src\/[^/]+\//, '')}:${panic[3]}`,
      should: /^note: test did not panic as expected/m.test(text),
      message: (panic?.[4] ?? text.split('\n').slice(1).join('\n')).trim(),
    };
  });
}
