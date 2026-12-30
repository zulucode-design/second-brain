// Catches a wait of a fixed length in a test: any `sleep(…)` in Rust, and in tests/*.mjs `setTimeout` that only
// resolves, `await setTimeout`, `sleep`, `delay` and `wait`.
// Does not see a wait whose length stands in a name, one in any loop or on a thread of its own, or a helper of
// another name. Honest tests of slow peers and kills do the first two.
import { closing, hitAt, rustFiles, scriptFiles } from '../source.mjs';

const RUST = /(?<![\w.:]|\bfn )(?:\w+::)*sleep\(/g;
const SCRIPT = /\bsetTimeout\((?:\w+|\(\)=>\w+\(\)),|\bawait setTimeout\(|\b(?:sleep|delay|wait)\(\d/g;

/** Whether a loop or another thread encloses the offset: a poll, or a slow peer the test plays. */
function harmless(code, at) {
  let depth = 0;
  for (let i = at; i >= 0; i -= 1) {
    if (code[i] === '}') depth += 1;
    if (code[i] === '{' && (depth -= 1) < 0) {
      if (/\b(?:for|while|loop)\b[^;{}]*$|\bspawn\([^;{}]*$/.test(code.slice(Math.max(0, i - 200), i))) return true;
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
      ...rustFiles(files, 'tests').filter(({ path }) => !path.endsWith('/live_tests.rs')).map((file) => [file, RUST]),
      ...scriptFiles(files, /^tests\/.*\.mjs$/).map((file) => [file, SCRIPT]),
    ];
    return sources.flatMap(([file, pattern]) => [...file.code.matchAll(pattern)].flatMap((match) => {
      const end = closing(file.code, match.index + match[0].indexOf('('));
      if (!/\d/.test(file.code.slice(match.index, end).replace(/,0\)$/, '')) || harmless(file.code, match.index)) return [];
      return [hitAt(file, match.index, end)];
    }));
  },
};
