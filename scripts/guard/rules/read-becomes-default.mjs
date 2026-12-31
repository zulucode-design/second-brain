// Catches `.ok()`, `unwrap_or…`, `map_or…` and `is_ok_and` after a read or a parse, in one statement, and an `if let Ok`,
// a `let … else` or a `match` that goes on without its error.
// Does not see a result named first, an error that is only logged, or a read that an `exists()` skips.
import { matchHits, rustFiles, statementHits } from '../source.mjs';

const READ = String.raw`(?:read_to_string\(|\bfs::read\(|\bFile::open\(|\bfrom_(?:str|slice|value|reader)\(|\.text\(\)|\.json\(\)|\.deserialize\(\))`;
const DEFAULT = new RegExp(String.raw`${READ}[^;]*(?:\.ok\(\)|unwrap_or_default\(\)|unwrap_or\(|unwrap_or_else\(\|_\w*\||\.map_or\(|\.map_or_else\(\|_\w*\||\.is_ok_and\()|\b(?:if|while) let Ok\([^;=]*\)=[^;]*${READ}`);
const GIVES_UP = new RegExp(String.raw`\blet Ok\(\w+\)=[^;{}]*${READ}[^;{}]*\belse\{(?:continue|return(?! Err\b))|\bmatch [^;{}]*${READ}[^;{}]*\{(?:[^{}]|\{[^{}]*\})*?\bErr\(_\w*\)=>(?!\{?(?:return )?Err\b)`, 'g');

export default {
  // A warning only: about half of today's hits are harmless, so it would cry wolf as a block.
  warning: true,
  forms: ['error-as-answer/unreadable-state-becomes-default'],
  say: 'Keep "could not read" apart from "empty". Only a missing file is empty; return every other error, or the next save overwrites what was there.',
  scan: (files) => [...statementHits(rustFiles(files), DEFAULT), ...matchHits(rustFiles(files), GIVES_UP)],
};
