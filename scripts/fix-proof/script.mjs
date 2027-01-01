// Taking what a fix added out of the imports of a Node test, so that its other tests can run without the fix.
import { dirname, resolve } from 'node:path';
import { closing, maskScript } from '../guard/source.mjs';

/** What a test file that could not be loaded lacks: a whole file, or one name that a module exports. */
export function missingImport(errors) {
  const name = errors.match(/The requested module '([^']+)' does not provide an export named '([\w$]+)'/);
  if (name) return { module: name[1], name: name[2] };
  const file = errors.match(/(?:Cannot find module|ENOENT: no such file or directory, open) '([^']+)'/);
  return file && { file: file[1] };
}

/** The names an import clause or a pattern such as `{ a: b, c }` brings, or undefined when one is not certain. */
function bindings(list) {
  const entries = list.split(/[{}[\],]/).map((entry) => entry.trim()).filter(Boolean);
  const names = entries.map((entry) => entry.match(/^(?:(?:[\w$]+|\*)\s+as\s+|[\w$]+\s*:\s*)?([\w$]+)$/)?.[1]);
  return names.every(Boolean) ? names : undefined;
}

/** Whether a place in masked code is outside all brackets. */
function atTop(code, place) {
  const before = code.slice(0, place);
  return before.match(/[([{]/g)?.length === before.match(/[)\]}]/g)?.length;
}

/** A `const` or `let` at the top level that declares one thing: where it ends and the names it brings. Undefined when either is not certain. */
function declaration(code, start) {
  const head = code.slice(start).match(/^(?:const|let)\s+([\w$]+|\{[^{}]*\}|\[[^[\]]*\])\s*=/);
  const names = head && atTop(code, start) && bindings(head[1]);
  for (let at = names ? start + head[0].length : code.length; at < code.length; at = /[([{]/.test(code[at]) ? closing(code, at) : at + 1) {
    if (code[at] === ';') return { end: at + 1, names };
    // Another name follows, or a statement without a semicolon may have ended with its line.
    if (code[at] === ',' || (code[at] === '\n' && !/^\s*\./.test(code.slice(at)))) return undefined;
  }
  return undefined;
}

/**
 * The test file without the import of what is missing, each other character where it was, and the names that went with
 * it. Only what names that very module goes, since the test would fail without any other: `path` is that of the test
 * file in `tree`. What is not certain to be one import or one declaration stays, because more than the missing could go
 * with it. All test files are in tests/ itself, as `pnpm test` runs no others, so in each of them a specifier means the same.
 */
export function withoutImport(text, { file, module, name }, path, tree) {
  // Found in the masked code, so that a string or a comment that looks like an import stays as it is.
  const code = maskScript(path, text);
  const strings = (start, end) => [...code.slice(start, end).matchAll(/(['"`])\s*\1/g)].map(({ 0: found, index }) => text.slice(start + index + 1, start + index + found.length - 1));
  const isFile = (string) => [dirname(path), tree].some((from) => resolve(from, string) === resolve(file));
  const cuts = [...code.matchAll(/^import\b(?:([^'"`;()]*)\bfrom)?\s*(['"])\s*\2;?/gm)].flatMap(({ 0: found, 1: clause = '', index }) => {
    const [from] = strings(index, index + found.length);
    const names = bindings(clause);
    if (file) return names && isFile(from) ? [{ start: index, end: index + found.length, names }] : [];
    const [all, before, list] = found.match(/^(import\s+(?:[\w$]+\s*,\s*)?\{)([^{}]*\})\s*from\b/) ?? [];
    const part = all && from === module && list.match(new RegExp(`(?<![\\w$])(?<!\\bas\\s+)${name.replaceAll('$', '\\$')}(?:\\s+as\\s+[\\w$]+)?\\s*(?:,|(?=\\}))`));
    const start = part && index + before.length + part.index;
    return part ? [{ start, end: start + part[0].length, names: bindings(part[0]) }] : [];
  });
  for (const { index: start } of file ? code.matchAll(/^(?:const|let)\b/gm) : []) {
    const { end, names } = declaration(code, start) ?? {};
    // One that only names the file, such as a list of paths, does not fail without it.
    if (end && /\b(?:import|require|readFile(?:Sync)?)\s*\(/.test(code.slice(start, end)) && strings(start, end).some(isFile)) cuts.push({ start, end, names });
  }
  return {
    text: cuts.reduce((all, { start, end }) => all.slice(0, start) + all.slice(start, end).replace(/[^\n]/g, ' ') + all.slice(end), text),
    names: cuts.flatMap(({ names }) => names),
  };
}

/**
 * Whether the test at a line and column, both counted from 1, could tell that `names` went from its file: it has one
 * somewhere in its text, also in a string, or code outside the tests has, which any test may use. Such a test would
 * fail or go on with another value because of the cut, so it proves nothing.
 */
export function mentions(path, text, names, line, column) {
  const code = maskScript(path, text);
  const at = text.split('\n').slice(0, line - 1).join('\n').length + (line > 1 ? 1 : 0) + column - 1;
  const starts = [...code.matchAll(/^\S/gm)].map(({ index }) => index).filter((start) => atTop(code, start));
  const word = new RegExp(`(?<![\\w$])(?:${names.map((name) => name.replaceAll('$', '\\$')).join('|')})(?![\\w$])`);
  return starts.some((start, index) => {
    const end = starts[index + 1] ?? text.length;
    // The title of a test changes nothing in it.
    const [call] = code.slice(start, end).match(/^(?:await\s+)?(?:test|it|describe|suite)\b(?:\(\s*(['"`])\s*\1)?/) ?? [''];
    const other = call && (at < start || at >= end);
    return !other && word.test(text.slice(start + call.length, end));
  });
}
