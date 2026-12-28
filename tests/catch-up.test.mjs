import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { transformWithEsbuild } from 'vite';

const source = await readFile(new URL('../src/lib/utils/catch-up.ts', import.meta.url), 'utf8');
const { code } = await transformWithEsbuild(source, 'catch-up.ts', {
  loader: 'ts',
  format: 'esm',
  target: 'esnext'
});
const { catchUpCount, followCatchUp, UNKNOWN_PROGRESS } = await import(
  `data:text/javascript;base64,${Buffer.from(code).toString('base64')}`
);

async function follow(answers, alive = () => true) {
  const log = [];
  await followCatchUp({
    read: async () => {
      const answer = answers.shift();
      if (answer instanceof Error) throw answer;
      return answer;
    },
    show: (progress) => log.push(progress),
    refresh: async () => { log.push('refresh'); },
    alive,
    pause: async () => {}
  });
  return log;
}

test('the count reads as progress through the new notes', () => {
  assert.equal(catchUpCount({ done: 2300, total: 10000 }), '2,300 of 10,000');
});

test('the notice is cleared before the lists refresh, once, when the pass ends', async () => {
  const first = { done: 0, total: 2 };
  const second = { done: 2, total: 2 };
  assert.deepEqual(await follow([first, second, null]), [first, second, null, 'refresh']);
});

test('a pass that ended before the first question still refreshes the lists', async () => {
  assert.deepEqual(await follow([null]), [null, 'refresh']);
});

test('a question that fails neither clears the notice nor ends the polling', async () => {
  const progress = { done: 0, total: 2 };
  const failure = new Error('no answer');
  assert.deepEqual(await follow([failure, progress, failure, null]), [progress, null, 'refresh']);
});

test('unknown progress shows the notice without a count', () => {
  assert.ok(UNKNOWN_PROGRESS);
  assert.equal(catchUpCount(UNKNOWN_PROGRESS), '');
});

test('a vault that is no longer shown neither updates nor refreshes', async () => {
  let asked = 0;
  assert.deepEqual(await follow([{ done: 0, total: 2 }, null], () => asked++ < 1), []);
});
