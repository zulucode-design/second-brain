import { writeFileSync } from 'node:fs';
import { relative, sep } from 'node:path';

// A reporter for `node --test` that writes one JSON line for each test to the file that scripts/verify.mjs names, one
// for each run, so that a run beside it cannot answer for it. A test is known by its file, its groups and its name, so
// it cannot pass for its namesake. It prints nothing.
export default async function* report(events) {
  const open = [];
  const lines = [];
  for await (const { type, data } of events) {
    if (type === 'test:start') open.splice(data.nesting, Infinity, data.name);
    if ((type !== 'test:pass' && type !== 'test:fail') || data.details?.type === 'suite') continue;
    lines.push(`${JSON.stringify({ name: [relative(process.cwd(), data.file ?? '').split(sep).join('/'), ...open.slice(0, data.nesting), data.name], passed: type === 'test:pass' && data.skip === undefined && data.todo === undefined })}\n`);
  }
  if (process.env.SB_PASSED_TESTS) writeFileSync(process.env.SB_PASSED_TESTS, lines.join(''));
}
