// Catches `.ok()`, `unwrap_or…` and `unwrap_or_else(|_| …)` after a read or a parse, in one statement.
// Does not see a `match` or an `if let` that does the same, or a result named first.
import { rustStatements } from '../source.mjs';

export default {
  // A warning only: about half of today's hits are harmless, so it would cry wolf as a block.
  warning: true,
  forms: ['error-as-answer/unreadable-state-becomes-default'],
  say: 'Keep "could not read" apart from "empty". Only a missing file is empty; return every other error, or the next save overwrites what was there.',
  scan: rustStatements(/(?:read_to_string|\bfs::read|from_str|from_slice|from_value|\.text\(\)|\.json\(\)|\.deserialize\(\))[^;]*(?:\.ok\(\)|unwrap_or_default\(\)|unwrap_or\(|unwrap_or_else\(\|_\w*\|)/),
};
