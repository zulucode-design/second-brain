// A reporter for `node --test` that prints one JSON line for each result, for scripts/fix-proof.mjs.
import { resolve } from 'node:path';

export default async function* report(events) {
  for await (const { type, data } of events) {
    if (type === 'test:stderr') yield `${JSON.stringify({ stderr: data.message })}\n`;
    if (type !== 'test:pass' && type !== 'test:fail') continue;
    if (data.details?.type === 'suite') continue;
    const { failureType, cause } = data.details?.error ?? {};
    yield `${JSON.stringify({
      name: data.name,
      key: `${data.file}:${data.line}:${data.column} ${data.name}`,
      // Node reports a file that cannot be loaded, or that holds no test, as a test named by its path.
      file: Boolean(data.file) && resolve(data.name) === resolve(data.file),
      result: data.skip !== undefined || data.todo !== undefined ? 'skipped' : type === 'test:pass' ? 'passed' : 'failed',
      timeout: failureType === 'testTimeoutFailure' || failureType === 'cancelledByParent',
      // `assert.throws` reports the error of a missing function as one that does not match.
      assertion: cause?.code === 'ERR_ASSERTION' && !/ is not (?:defined|a function|a constructor)\b/.test(cause.actual?.message),
      message: String(cause?.message ?? cause ?? ''),
      kind: cause?.name,
    })}\n`;
  }
}
