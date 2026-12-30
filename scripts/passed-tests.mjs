import { relative, sep } from 'node:path';

// A reporter for `node --test` that writes one JSON line for each test, for scripts/verify.mjs. A test is known by its
// file, its groups and its name, so it cannot pass for its namesake.
export default async function* report(events) {
  const open = [];
  for await (const { type, data } of events) {
    if (type === 'test:start') open.splice(data.nesting, Infinity, data.name);
    if ((type !== 'test:pass' && type !== 'test:fail') || data.details?.type === 'suite') continue;
    yield `${JSON.stringify({ name: [relative(process.cwd(), data.file ?? '').split(sep).join('/'), ...open.slice(0, data.nesting), data.name], passed: type === 'test:pass' && data.skip === undefined && data.todo === undefined })}\n`;
  }
}
