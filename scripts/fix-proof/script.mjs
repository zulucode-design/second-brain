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

/** A `const` or `let` at the top level that declares one thing: where it ends and the names it brings. Undefined when either is not certain. */
function declaration(code, start) {
  const head = code.slice(start).match(/^(?:const|let)\s+([\w$]+|\{[^{}]*\}|\[[^[\]]*\])\s*=/);
  const before = code.slice(0, start);
  const top = before.match(/[([{]/g)?.length === before.match(/[)\]}]/g)?.length;
  const names = head && top && bindings(head[1]);
  for (let at = names ? start + head[0].length : code.length; at < code.length; at = /[([{]/.test(code[at]) ? closing(code, at) : at + 1) {
    if (code[at] === ';') return { end: at + 1, names };
    // Another name follows, or a statement without a semicolon may have ended with its line.
    if (code[at] === ',' || (code[at] === '\n' && !/^\s*\./.test(code.slice(at)))) return undefined;
  }
  return undefined;
}

/**
 * The test file without the import of what is missing, each other line where it was. Every use of a name it brought now
 * throws, whatever else had such a name: so a test that uses one fails with the fix in place as well, and proves nothing. Only what names that very module goes, since the test would fail without any other:
 * `path` is that of the test file in `tree`. What is not certain to be one import or one declaration stays, because more
 * than the missing could go with it.
 * All test files are in tests/ itself, as `pnpm test` runs no others, so in each of them a specifier means the same.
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
  const rest = cuts.reduce((all, { start, end }) => all.slice(0, start) + all.slice(start, end).replace(/[^\n]/g, ' ') + all.slice(end), text);
  // A property of the global object is the one thing that can throw on each use, also on `typeof`.
  return cuts.flatMap(({ names }) => names).map((gone) => `Object.defineProperty(globalThis, '${gone}', { get() { throw new ReferenceError('${gone} is missing'); } }); `).join('') + rest;
}
