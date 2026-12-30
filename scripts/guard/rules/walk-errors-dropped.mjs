// Catches a walk or a `read_dir` whose errors go through `flatten()`, `filter_map(ok)` or `if let Ok`, or whose
// failed entry or folder leads straight to `continue` or `return`.
// Does not see a walk kept under a name and flattened later, an entry not named `entry`, or an error that is only
// logged.
import { lineAt, rustFiles, rustStatements, squeeze } from '../source.mjs';

const DROPS = rustStatements(/filter_map\(\s*(?:\|\w+\| \w+\.ok\(\)|Result::ok)\s*\)|(?:WalkDir::new|read_dir\()[^;]*\.flatten\(\)|\b(?:if|while) let Ok\(\w+\) = (?:[\w:]*\bread_dir\(|\w*entry(?:\.\w+\(\))* ?\{)/);
const GIVES_UP = /\blet\s+Ok\((?:mut\s+)?\w+\)\s*=\s*(?:[\w:\s]*\bread_dir\s*\([^;{]*|\w*entry(?:\.\w+\(\))*)\s*else\s*\{\s*(?:continue|return(?!\s+Err\b))|\bmatch\s+\w*entry(?:\.\w+\(\))*\s*\{[^{}]*\bErr\(_\w*\)\s*=>\s*(?:\{\s*)?continue/g;

export default {
  forms: ['error-as-answer/incomplete-walk-taken-as-whole'],
  say: 'Keep the errors of the walk and tell the caller that it is incomplete. A walk that skipped a folder must not pass for the whole vault.',
  scan: (files) => [...DROPS(files), ...rustFiles(files).flatMap(({ path, text, code }) => [...code.matchAll(GIVES_UP)].map((match) => {
    const shown = squeeze(text.slice(match.index, match.index + match[0].length));
    return { path, line: lineAt(text, match.index), at: match.index, key: shown, core: '', text: shown };
  }))],
};
