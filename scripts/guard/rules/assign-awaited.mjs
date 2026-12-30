// Catches an `await` on the right of `??=`, `||=` and `&&=`, and of `x = x ?? …`, `||` and `&&`.
// Does not see a step behind a condition of its own, or `first ?? await stop()` under a new name: honest code that
// looks something up says both.
import { scriptFiles, statementHits } from '../source.mjs';

export default {
  forms: ['half-applied/cleanup-chain-stops-at-first-failure'],
  say: 'Await the step first, then keep its result: `const next = await step(); failure ??= next;`. The short form skips the step once the left side is set.',
  scan: (files) => statementHits(scriptFiles(files, /^(?!docs\/)/), /(?:\?\?=|\|\|=|&&=|(?<![\w.$[\]])([\w.$[\]]+)=\1(?:\?\?|\|\||&&))[^;{}]*\bawait\b/),
};
