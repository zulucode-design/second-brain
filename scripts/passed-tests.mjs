// A reporter for `node --test` that writes one JSON line for each test, for scripts/verify.mjs.
export default async function* report(events) {
  for await (const { type, data } of events) {
    if ((type !== 'test:pass' && type !== 'test:fail') || data.details?.type === 'suite') continue;
    yield `${JSON.stringify({ name: data.name, passed: type === 'test:pass' && data.skip === undefined && data.todo === undefined })}\n`;
  }
}
