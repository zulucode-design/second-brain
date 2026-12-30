import { basename } from 'node:path';

// A reporter for `node --test` that writes one JSON line for each test, for scripts/verify.mjs. A test is known by its
// file, its groups and its name, as in `editor.test.mjs > a group > it holds`, so it cannot pass for its namesake.
export default async function* report(events) {
  const open = [];
  for await (const { type, data } of events) {
    if (type === 'test:start') open.splice(data.nesting, Infinity, data.name);
    if ((type !== 'test:pass' && type !== 'test:fail') || data.details?.type === 'suite') continue;
    const name = [basename(data.file ?? ''), ...open.slice(0, data.nesting), data.name].join(' > ');
    yield `${JSON.stringify({ name, passed: type === 'test:pass' && data.skip === undefined && data.todo === undefined })}\n`;
  }
}
