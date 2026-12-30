// Catches a wait of a fixed length in a test: any `sleep(…)` in Rust, and in tests/*.mjs `setTimeout` that only
// resolves, `await setTimeout`, `sleep`, `delay` and `wait`.
// Does not see a wait whose length stands in a name, one in any loop or on a thread of its own, or a helper of
// another name. Honest tests of slow peers and kills do the first two.
import { closing, lineAt, mask, rustFiles, squeeze } from '../source.mjs';

const RUST = /(?<![\w.:]|\bfn )(?:\w+\s*::\s*)*sleep\s*\(/g;
const SCRIPT = /\bsetTimeout\s*\(\s*(?:\w+|\(\)\s*=>\s*\w+\(\))\s*,|\bawait\s+setTimeout\s*\(|\b(?:sleep|delay|wait)\s*\(\s*\d/g;

/** Whether a loop or another thread encloses the offset: a poll, or a slow peer the test plays. */
function harmless(code, at) {
  let depth = 0;
  for (let i = at; i >= 0; i -= 1) {
    if (code[i] === '}') depth += 1;
    if (code[i] === '{' && (depth -= 1) < 0) {
      if (/(?:^|[;{}\s])(?:for|while|loop)\b[^;{}]*$|\bspawn\([^;{}]*$/.test(code.slice(Math.max(0, i - 200), i))) return true;
      depth = 0;
    }
  }
  return false;
}

export default {
  forms: ['weak-test/thread-timing-test', 'weak-test/harness-fixed-delay-or-early-signal'],
  say: 'Wait for the event itself: a channel, a promise, or a loop that checks for it with a time limit.',
  scan(files) {
    const sources = [
      // The live tests wait on real peers, run by hand and are never part of a gate.
      ...rustFiles(files).filter(({ path }) => !path.endsWith('/live_tests.rs')).map(({ path, text, tests }) => [path, text, tests, RUST]),
      ...[...files].filter(([path]) => /^tests\/.*\.mjs$/.test(path)).map(([path, text]) => [path, text, mask(path, text), SCRIPT]),
    ];
    return sources.flatMap(([path, text, code, pattern]) => [...code.matchAll(pattern)].flatMap((match) => {
      const open = match.index + match[0].indexOf('(');
      const shown = squeeze(text.slice(match.index, closing(code, open)));
      if (!/\d/.test(shown.replace(/,\s*0\s*\)$/, '')) || harmless(code, match.index)) return [];
      return [{ path, line: lineAt(text, match.index), at: match.index, key: shown, core: '', text: shown }];
    }));
  },
};
