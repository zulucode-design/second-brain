// Catches a write, rename, copy, flush, commit, kill, save or pause whose error goes into `_`, `drop`, `.ok()`,
// `.is_ok()` or a default that nobody reads, into an empty `Err` arm, or past an `if let Ok` without `else`.
// Does not see a call with another name, such as a removal or a `wait`, a result kept under a name, or an error
// that is logged and then reported as done.
import { closing, matchHits, rustFiles, statementHits } from '../source.mjs';

// The calls whose failure matters. Most of the app's `let _ =` drop a result nobody needs, so a list of the
// harmless ones would redden honest code.
const EFFECT = String.raw`(?:\bfs::(?:write|copy|rename|set_permissions|create_dir_all)\(|\bdurable::\w+\(|\.(?:write_all|sync_all|flush|commit)\(|\.kill\(\)|\b\w*(?:save|persist|rename|pause)\w*\()`;
const DROPPED = new RegExp(String.raw`^(?:let )?_(?::[^=]+)?=(?!>)(?![^;]*\?;)[^;]*${EFFECT}|^(?!let |return\b|break\b|\w+=)[^;]*${EFFECT}[^;]*\.(?:is_ok\(\)|is_err\(\)|unwrap_or_default\(\)|unwrap_or\(\(\)\)|unwrap_or_else\(\|\w+\|\(\)\));$|${EFFECT}[^;]*\.ok\(\);$`);
const DROP = /(?<=[;{}|]|=>|^)drop\(/g;
const EMPTY = new RegExp(String.raw`\bif let Err\(\w+\)=[^;{}]*${EFFECT}[^;{}]*\{\}|\bmatch [^;{}]*${EFFECT}[^;{}]*\{(?:[^{}]|\{[^{}]*\})*?\bErr\(_\w*\)=>(?:\{\}|\(\))`, 'g');
const ONLY_OK = new RegExp(String.raw`\bif let Ok\([^;{}=]*\)=[^;{}]*${EFFECT}[^;{}]*\{`, 'g');

/** Whether one of the calls in what `drop` gets has no `?` for its own error. One for an argument or for the receiver does not count. */
const loses = (code) => [...code.matchAll(new RegExp(EFFECT, 'g'))].some(({ 0: call, index }) => {
  let at = call.endsWith(')') ? index + call.length : closing(code, index + call.length - 1);
  for (let next; (next = code.slice(at).match(/^\.(?:await\b|\w+\()/)); ) at = next[0].endsWith('(') ? closing(code, at + next[0].length - 1) : at + next[0].length;
  return code[at] !== '?';
});

export default {
  forms: ['error-as-answer/success-over-ignored-errors', 'race/stop-not-confirmed'],
  say: 'Return the error, or log it and report the step as failed. A write, rename, kill or pause that failed must not read as done.',
  scan: (files) => [...statementHits(rustFiles(files), DROPPED), ...matchHits(rustFiles(files), EMPTY), ...matchHits(rustFiles(files), ONLY_OK, (code, end) => !code.startsWith('else', closing(code, end - 1)) && end),
    ...matchHits(rustFiles(files), DROP, (code, end) => (loses(code.slice(end, closing(code, end - 1))) ? closing(code, end - 1) : undefined))],
};
