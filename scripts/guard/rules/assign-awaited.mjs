import { scriptStatements } from '../source.mjs';

export default {
  forms: ['half-applied/cleanup-chain-stops-at-first-failure'],
  say: 'Await the step first, then keep its result: `const next = await step(); failure ??= next;`. The short form skips the step once the left side is set.',
  scan: scriptStatements(/(?:\?\?=|\|\|=|&&=)\s*await\b/, ['src/', 'scripts/']),
};
