// Taking what a fix added out of the imports of a Node test, so that its other tests can run without the fix.
import { dirname, resolve } from 'node:path';
import { maskScript } from '../guard/source.mjs';

/** What a test file that could not be loaded lacks: a whole file, or one name that a module exports. */
export function missingImport(errors) {
  const name = errors.match(/The requested module '([^']+)' does not provide an export named '([\w$]+)'/);
  if (name) return { module: name[1], name: name[2] };
  const file = errors.match(/(?:Cannot find module|ENOENT: no such file or directory, open) '([^']+)'/);
  return file && { file: file[1] };
}

/**
 * The test file without the import of what is missing, each other character where it was. The names it
 * brought are then undeclared, so a test that uses one ends in a ReferenceError, which proves nothing. Only what names
 * that very module goes, since the test would fail without any other: `path` is that of the test file in `tree`.
 * All test files are in tests/ itself, as `pnpm test` runs no others, so in each of them a specifier means the same.
 */
export function withoutImport(text, { file, module, name }, path, tree) {
  // Found in the masked code, so that a string or a comment that looks like an import stays as it is.
  const code = maskScript(path, text);
  const literals = (start, end) => [...code.slice(start, end).matchAll(/(['"`])\s*\1/g)].map(({ 0: found, index }) => text.slice(start + index + 1, start + index + found.length - 1));
  const cuts = [...code.matchAll(/^(?:import|const|let)\b[\s\S]*?;[ \t]*$/gm)].flatMap(({ 0: masked, index }) => {
    const end = index + masked.length;
    if (file) return literals(index, end).some((literal) => [dirname(path), tree].some((from) => resolve(from, literal) === resolve(file))) ? [[index, masked.length]] : [];
    const from = masked.search(/\bfrom\s*['"]/);
    if (!masked.startsWith('import') || from < 0 || literals(index + from, end)[0] !== module) return [];
    const found = masked.match(new RegExp(`(?<=[{,\\s])${name.replaceAll('$', '\\$')}(?:\\s+as\\s+[\\w$]+)?\\s*(?:,|(?=\\}))`));
    return found ? [[index + found.index, found[0].length]] : [];
  });
  return cuts.reduce((rest, [start, length]) => rest.slice(0, start) + rest.slice(start, start + length).replace(/[^\n]/g, ' ') + rest.slice(start + length), text);
}
