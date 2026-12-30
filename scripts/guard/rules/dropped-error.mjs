import { rustStatements } from '../source.mjs';

// This names the calls whose failure matters. Most of the app's `let _ =` drop a result nobody needs, so
// a list of the harmless ones would redden honest code. A call with another name passes.
const EFFECT = String.raw`(?:\bfs::(?:write|copy|rename)\(|\bdurable::\w+\(|\.kill\(\)|\b\w*(?:save|persist|rename|pause)\w*\()`;

export default {
  forms: ['error-as-answer/success-over-ignored-errors', 'race/stop-not-confirmed'],
  say: 'Return the error, or log it and report the step as failed. A write, rename, kill or pause that failed must not read as done.',
  scan: rustStatements(new RegExp(String.raw`^\s*let _ = (?![^;]*\?\s*;)[^;]*${EFFECT}|${EFFECT}[^;]*\.ok\(\)\s*;$`)),
};
