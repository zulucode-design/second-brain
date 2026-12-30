// Catches `let _ =`, `_ =` and `.ok();` on a write, rename, copy, flush, kill, save or pause.
// Does not see a call with another name, nor an error dropped by `if let Ok`, `is_ok()` or an empty arm.
import { rustStatements } from '../source.mjs';

// The calls whose failure matters. Most of the app's `let _ =` drop a result nobody needs, so a list of the
// harmless ones would redden honest code.
const EFFECT = String.raw`(?:\bfs::(?:write|copy|rename)\(|\bdurable::\w+\(|\.(?:write_all|sync_all|flush)\(|\.kill\(\)|\b\w*(?:save|persist|rename|pause)\w*\()`;

export default {
  forms: ['error-as-answer/success-over-ignored-errors', 'race/stop-not-confirmed'],
  say: 'Return the error, or log it and report the step as failed. A write, rename, kill or pause that failed must not read as done.',
  scan: rustStatements(new RegExp(String.raw`^(?:let )?_(?:: [^=]+)? = (?![^;]*\?\s*;)[^;]*${EFFECT}|${EFFECT}[^;]*\.ok\(\)\s*;$`)),
};
