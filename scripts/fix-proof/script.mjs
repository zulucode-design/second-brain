// Taking what a fix added out of the imports of a Node test, so that its other tests can run without the fix.
import { dirname, resolve } from 'node:path';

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
  const literals = (statement) => [...statement.matchAll(/(['"`])((?:(?!\1)[^\\\n])+)\1/g)].map((match) => match[2]);
  const wipe = (found) => found.replace(/[^\n]/g, ' ');
  return text.replace(/^(?:import|const|let)\b[\s\S]*?;[ \t\r]*$/gm, (statement) => {
    if (file) return literals(statement).some((literal) => [dirname(path), tree].some((from) => resolve(from, literal) === resolve(file))) ? wipe(statement) : statement;
    if (!statement.startsWith('import') || statement.match(/\bfrom\s*(['"])(.*?)\1/)?.[2] !== module) return statement;
    return statement.replace(new RegExp(`(?<=[{,\\s])${name.replaceAll('$', '\\$')}(?:\\s+as\\s+[\\w$]+)?\\s*(?:,|(?=\\}))`), wipe);
  });
}
