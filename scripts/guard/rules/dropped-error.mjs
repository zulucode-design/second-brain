// Catches a write, rename, copy, flush, commit, kill, save or pause whose error goes into `_`, `drop`, `.ok()`,
// `.is_ok()` or a default that nobody reads, into an empty `Err` arm, or past an `if let Ok` without `else`.
// Does not see a call with another name, such as a removal or a `wait`, a result kept under a name, or an error
// that is logged and then reported as done.
import { closing, hitAt, rustFiles, statementHits } from '../source.mjs';

// The calls whose failure matters. Most of the app's `let _ =` drop a result nobody needs, so a list of the
// harmless ones would redden honest code.
const EFFECT = String.raw`(?:\bfs::(?:write|copy|rename|set_permissions|create_dir_all)\(|\bdurable::\w+\(|\.(?:write_all|sync_all|flush|commit)\(|\.kill\(\)|\b\w*(?:save|persist|rename|pause)\w*\()`;
const DROPPED = new RegExp(String.raw`^(?:(?:let )?_(?::[^=]+)?=|drop\()(?![^;]*\?;)[^;]*${EFFECT}|^(?!let |return\b|\w+=)[^;]*${EFFECT}[^;]*\.(?:is_ok\(\)|is_err\(\)|unwrap_or_default\(\)|unwrap_or\(\(\)\)|unwrap_or_else\(\|\w+\|\(\)\));$|${EFFECT}[^;]*\.ok\(\);$`);
const EMPTY = new RegExp(String.raw`\bif let Err\(\w+\)=[^;{}]*${EFFECT}[^;{}]*\{\}|\bmatch [^;{}]*${EFFECT}[^;{}]*\{(?:[^{}]|\{[^{}]*\})*?\bErr\(_\w*\)=>(?:\{\}|\(\))`, 'g');
const ONLY_OK = new RegExp(String.raw`\bif let Ok\([^;{}=]*\)=[^;{}]*${EFFECT}[^;{}]*\{`, 'g');

export default {
  forms: ['error-as-answer/success-over-ignored-errors', 'race/stop-not-confirmed'],
  say: 'Return the error, or log it and report the step as failed. A write, rename, kill or pause that failed must not read as done.',
  scan: (files) => [...statementHits(rustFiles(files), DROPPED), ...rustFiles(files).flatMap((file) => [
    ...[...file.code.matchAll(EMPTY)].map((match) => hitAt(file, match.index, match.index + match[0].length)),
    ...[...file.code.matchAll(ONLY_OK)].filter((match) => !file.code.startsWith('else', closing(file.code, match.index + match[0].length - 1))).map((match) => hitAt(file, match.index, match.index + match[0].length)),
  ])],
};
