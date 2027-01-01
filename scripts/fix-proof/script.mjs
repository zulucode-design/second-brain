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

/** Where a top-level `const` or `let` ends that declares one thing, or -1 when its end is not certain. */
function declarationEnd(code, start) {
  const head = code.slice(start).match(/^(?:const|let)\s+(?:[\w$]+|\{[^{}]*\}|\[[^[\]]*\])\s*=/);
  for (let at = head ? start + head[0].length : code.length; at < code.length; at = /[([{]/.test(code[at]) ? closing(code, at) : at + 1) {
    if (code[at] === ';') return at + 1;
    // Another name follows, or a statement without a semicolon may have ended with its line.
    if (code[at] === ',' || (code[at] === '\n' && !/^\s*\./.test(code.slice(at)))) return -1;
  }
  return -1;
}

/**
 * The test file without the import of what is missing, each other character where it was. The names it
 * brought are then undeclared, so a test that uses one ends in a ReferenceError, which proves nothing. Only what names
 * that very module goes, since the test would fail without any other: `path` is that of the test file in `tree`.
 * What is not certain to be one import or one declaration stays, because more than the missing could go with it.
 * All test files are in tests/ itself, as `pnpm test` runs no others, so in each of them a specifier means the same.
 */
export function withoutImport(text, { file, module, name }, path, tree) {
  // Found in the masked code, so that a string or a comment that looks like an import stays as it is.
  const code = maskScript(path, text);
  const strings = (start, end) => [...code.slice(start, end).matchAll(/(['"`])\s*\1/g)].map(({ 0: found, index }) => text.slice(start + index + 1, start + index + found.length - 1));
  const isFile = (string) => [dirname(path), tree].some((from) => resolve(from, string) === resolve(file));
  const cuts = [...code.matchAll(/^import\b(?:[^'"`;()]*\bfrom)?\s*(['"])\s*\1;?/gm)].flatMap(({ 0: found, index }) => {
    const [from] = strings(index, index + found.length);
    if (file) return isFile(from) ? [[index, index + found.length]] : [];
    const [all, before, names] = found.match(/^(import\s+(?:[\w$]+\s*,\s*)?\{)([^{}]*\})\s*from\b/) ?? [];
    const part = all && from === module && names.match(new RegExp(`(?<![\\w$])(?<!\\bas\\s+)${name.replaceAll('$', '\\$')}(?:\\s+as\\s+[\\w$]+)?\\s*(?:,|(?=\\}))`));
    return part ? [[index + before.length + part.index, index + before.length + part.index + part[0].length]] : [];
  });
  for (const { index } of file ? code.matchAll(/^(?:const|let)\b/gm) : []) {
    const end = declarationEnd(code, index);
    // One that only names the file, such as a list of paths, does not fail without it.
    if (end > 0 && /\b(?:import|require|readFile(?:Sync)?)\s*\(/.test(code.slice(index, end)) && strings(index, end).some(isFile)) cuts.push([index, end]);
  }
  return cuts.reduce((rest, [start, end]) => rest.slice(0, start) + rest.slice(start, end).replace(/[^\n]/g, ' ') + rest.slice(end), text);
}
