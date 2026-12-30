// Catches a walk or a `read_dir` whose errors go through `flatten()`, `filter_map(ok)` or `if let Ok`, or whose
// failed entry or folder leads straight to `continue` or `return`.
// Does not see a walk kept under a name and flattened later, an entry not named `entry`, or an error that is only
// logged.
import { matchHits, rustFiles, statementHits } from '../source.mjs';

const DROPS = /filter_map\((?:\|\w+\|\w+\.ok\(\)|Result::ok)\)|(?:WalkDir::new|read_dir\()[^;]*\.flatten\(\)|\b(?:if|while) let Ok\(\w+\)=(?:[\w:.]*\bread_dir\(|\w*entry(?:\.\w+\(\))*\{)/;
const GIVES_UP = /\blet Ok\(\w+\)=(?:[\w:.]*\bread_dir\([^;{]*|\w*entry(?:\.\w+\(\))*) ?else\{(?:continue|return(?! Err\b))|\bmatch \w*entry(?:\.\w+\(\))*\{[^{}]*\bErr\(_\w*\)=>\{?(?:continue|return(?! Err\b))/g;

export default {
  forms: ['error-as-answer/incomplete-walk-taken-as-whole'],
  say: 'Keep the errors of the walk and tell the caller that it is incomplete. A walk that skipped a folder must not pass for the whole vault.',
  scan: (files) => [...statementHits(rustFiles(files), DROPS), ...matchHits(rustFiles(files), GIVES_UP)],
};
