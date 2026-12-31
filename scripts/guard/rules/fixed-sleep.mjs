// Catches a wait of a fixed length in a test: `sleep`, `sleep_until` and `park_timeout` in Rust, and in tests/*.mjs a
// `setTimeout` that only resolves, `await setTimeout`, `Atomics.wait`, `sleep`, `delay`, `wait` and a helper that the
// file makes of these or imports under another name.
// Does not see a wait whose length stands in a name, one in any loop or on a thread of its own, a helper from another
// file, or a `sleep` command. Honest tests of slow peers and kills do the first two.
import { closing, hitAt, rustFiles, scriptFiles } from '../source.mjs';

const RUST = /(?<![\w.:]|\bfn )(?:\w+::)*(?:sleep|sleep_until|park_timeout)\(/g;
const RESOLVES = String.raw`(?:\w+|\(\)=>\{?(?!reject)\w+\([\w'"]*\);?\}?),`;
const HELPER = /\b(?:const |let |function )(\w+)(?:=|\()[^;]*?new Promise\([^;]*?setTimeout\(\w+,\w+\)|\b(?:setTimeout|sleep|delay|wait) as (\w+)/g;
const scriptWaits = (code) => {
  const names = [...code.matchAll(HELPER)].map((match) => match[1] ?? match[2]).join('|');
  return new RegExp(String.raw`\bsetTimeout\(${RESOLVES}|\bawait setTimeout\(|\bAtomics\.wait\(|\b(?:sleep|delay|wait|waitForTimeout${names && `|${names}`})\(\d`, 'g');
};

/** Whether a loop or another thread encloses the offset: a poll, or a slow peer the test plays. */
function harmless(code, at) {
  const waited = (end) => /\b(?:for|while|loop)\b[^;{}]*$|\bspawn\([^;{}]*$/.test(code.slice(Math.max(0, end - 200), end));
  if (waited(at)) return true;
  let depth = 0;
  for (let i = at; i >= 0; i -= 1) {
    if (code[i] === '}') depth += 1;
    if (code[i] === '{' && (depth -= 1) < 0) {
      if (waited(i)) return true;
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
      ...scriptFiles(files, /^tests\/.*\.mjs$/).map((file) => [file, scriptWaits(file.code)]),
    ];
    return sources.flatMap(([file, pattern]) => [...file.code.matchAll(pattern)].flatMap((match) => {
      const end = closing(file.code, match.index + match[0].indexOf('('));
      if (!/\d/.test(file.code.slice(match.index, end).replace(/,0\)$/, '')) || harmless(file.code, match.index)) return [];
      return [hitAt(file, match.index, end)];
    }));
  },
};
