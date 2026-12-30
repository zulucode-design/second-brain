// Rust keeps tests inside the source files, so taking a fix out of a file must leave its tests in.
import { closing, isTestFile, lineAt, maskRust, testRanges } from '../guard/source.mjs';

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
 * a line that only test builds compile, such as a hook inside a function, names its `holder` line.
 */
export function split(text) {
  const code = maskRust(text);
  const ranges = testRanges(code).map(([start, end]) => ({ start, end, top: depthAt(code, start) === 0, holder: holder(code, start) }));
  const [body, tests] = [[], []];
  let offset = 0;
  for (const [number, line] of text.split('\n').entries()) {
    const first = offset + Math.max(0, line.search(/\S/));
    const range = ranges.find(({ start, end }) => start <= first && first < end);
    if (range?.top) tests.push(line);
    else body.push({ line, number, holder: range?.holder });
    offset += line.length + 1;
  }
  return { body, tests };
}

const tagged = (body) => body.map(({ line, holder: inTest }) => `${inTest === undefined ? 'P' : 'T'}${line}\n`).join('');

/** Tells whether some lines, added in one piece, are whole items at the top level and not a part of an older one. */
function itemFinder(text) {
  let depth = 0;
  const depths = maskRust(text).split('\n').map((line) => {
    const start = depth;
    let least = depth;
    for (const char of line) {
      if (char === '{') depth += 1;
      else if (char === '}') least = Math.min(least, depth -= 1);
    }
    return { start, least, end: depth };
  });
  return (lines) => {
    const range = lines.map(({ number }) => depths[number]);
    return range.length > 0 && range[0].start === range.at(-1).end && Math.min(...range.map(({ least }) => least)) === 0;
  };
}

/**
 * The body of `now` with the shipped code of `old`. `diff` gives the hunks between two texts as
 * [oldStart, oldCount, newStart, newCount]. A test hook stays when the block that holds it was there before.
 * With `keepItems` the functions, types and other items that `now` added stay too, used by nothing old.
 */
export function oldBody(now, old, diff, keepItems) {
  const [after, before] = [split(now).body, split(old).body];
  const hunks = diff(tagged(before), tagged(after));
  const isItem = itemFinder(now);
  const added = new Set(hunks.flatMap(([, , start, count]) => after.slice(start, start + count).map(({ number }) => number)));
  const lines = [];
  let from = 0;
  for (const [start, count, newStart, newCount] of hunks) {
    lines.push(...before.slice(from, start).map(({ line }) => line));
    const shipped = before.slice(start, start + count).filter((entry) => entry.holder === undefined).map(({ line }) => line);
    const arrived = after.slice(newStart, newStart + newCount);
    from = start + count;
    if (keepItems && !count && isItem(arrived)) {
      lines.push(...arrived.map(({ line }) => line));
      continue;
    }
    const hooks = arrived.filter((entry) => entry.holder !== undefined && !added.has(entry.holder)).map(({ line }) => line);
    lines.push(...(arrived[0]?.holder === undefined ? [...shipped, ...hooks] : [...hooks, ...shipped]));
  }
  return [...lines, ...before.slice(from).map(({ line }) => line)].join('\n');
}

export const bodyOf = (text) => split(text).body.map(({ line }) => line).join('\n');
export const withTests = (body, text) => `${body}\n${split(text).tests.join('\n')}\n`;

/** Whether the line `number` of a file, counted from 1, belongs to its tests. */
function inTests(path, text, number) {
  if (isTestFile(path)) return true;
  const code = maskRust(text);
  return testRanges(code).some(([start, end]) => lineAt(code, start) <= number && number <= lineAt(code, end - 1));
}

/** The tests of a file: their full names, as cargo prints them, and their text. */
export function testFunctions(path, text) {
  const code = maskRust(text);
  const file = path.replace(/^src-tauri\/src\//, '').replace(/\.rs$/, '').split('/');
  if (['mod', 'lib', 'main'].includes(file.at(-1))) file.pop();
  const modules = [...code.matchAll(/\bmod\s+(\w+)\s*\{/g)].map((match) => ({ name: match[1], start: match.index, end: closing(code, match.index + match[0].length - 1) }));
  return new Map([...code.matchAll(/#\[(?:tokio::)?test\b/g)].flatMap((match) => {
    const head = code.slice(match.index).match(/\bfn\s+(\w+)/);
    if (!head) return [];
    const end = closing(code, code.indexOf('{', match.index + head.index));
    const inside = modules.filter(({ start, end: last }) => start < match.index && match.index < last).map(({ name }) => name);
    return [[[...file, ...inside, head[1]].join('::'), text.slice(match.index, end)]];
  }));
}

/** The names of the tests that differ between two texts of a file. Every one, when only what they share differs. */
export function changedTests(path, now, old) {
  const [after, before] = [testFunctions(path, now), testFunctions(path, old)];
  const changed = [...after].filter(([name, text]) => before.get(name) !== text).map(([name]) => name);
  if (changed.length) return changed;
  const shared = (text) => (isTestFile(path) ? text : split(text).tests.join('\n'));
  return shared(now) === shared(old) ? [] : [...after.keys()];
}

const wipe = (text, start, end) => text.slice(0, start) + text.slice(start, end).replace(/[^\n]/g, ' ') + text.slice(end);

/** The errors of a failed build: the message, and the file under src-tauri and the line of each. */
export const buildErrors = (output) => [...output.matchAll(/^error(?:\[E\d+\])?: (.*)\n\s*--> (.+?):(\d+):\d+$/gm)]
  .map(([, message, path, line]) => ({ message, path: path.replaceAll('\\', '/'), line: Number(line) }));

/**
 * The file without the test functions and imports that its build errors point to, or null when an error
 * lies anywhere else. One test of a helper that a fix added would otherwise hide every other test of the file.
 */
export function withoutBroken(path, text, errors) {
  const code = maskRust(text);
  const functions = [...code.matchAll(/(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?\bfn\s+\w+/g)].map((match) => ({ start: match.index, end: closing(code, code.indexOf('{', match.index + match[0].length)) }));
  const imports = [...code.matchAll(/\buse\s[^;]*;/g)].map((match) => ({ start: match.index, end: match.index + match[0].length }));
  const starts = text.split('\n').reduce((all, line) => [...all, all.at(-1) + line.length + 1], [0]);
  let kept = text;
  for (const { message, line } of errors) {
    if (!inTests(path, text, line)) return null;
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
