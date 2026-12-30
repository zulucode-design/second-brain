// Taking what a fix added out of the imports of a Node test, so that its other tests can run without the fix.
import { basename } from 'node:path';

/** What a test file that could not be loaded lacks: a whole file, or one name that a module exports. */
export function missingImport(errors) {
  const name = errors.match(/The requested module '([^']+)' does not provide an export named '([\w$]+)'/);
  if (name) return { module: name[1], name: name[2] };
  const file = errors.match(/(?:Cannot find module|ENOENT: no such file or directory, open) '([^']+)'/);
  return file && { file: basename(file[1].replaceAll('\\', '/')) };
}

/**
 * The test file without the import of what is missing, each other character where it was. The names it
 * brought are then undeclared, so a test that uses one ends in a ReferenceError, which proves nothing.
 */
export function withoutImport(text, { file, module, name }) {
  const wipe = (found) => found.replace(/[^\n]/g, ' ');
  return text.replace(/^(?:import|const|let)\b[\s\S]*?;[ \t\r]*$/gm, (statement) => {
    if (file) return statement.includes(`/${file}`) ? wipe(statement) : statement;
    if (!statement.startsWith('import') || !statement.includes(module)) return statement;
    return statement.replace(new RegExp(`(?<=[{,\\s])${name.replaceAll('$', '\\$')}(?:\\s+as\\s+[\\w$]+)?\\s*(?:,|(?=\\}))`), wipe);
  });
}
