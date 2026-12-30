import assert from 'node:assert/strict';
import test from 'node:test';
import { loadRules, newHits, samples } from '../scripts/guard/check.mjs';

const rules = await loadRules();

// A check that was never seen to fail is not trusted, so every rule must go red on old code.
for (const rule of rules) {
  const all = samples(rule.id);

  test(`${rule.id} has a bad and a good sample`, () => {
    assert.ok(all.some(({ bad }) => bad));
    assert.ok(all.some(({ bad }) => !bad));
  });

  for (const { name, bad, files, base } of all) {
    test(`${rule.id} ${bad ? 'fails on' : 'accepts'} ${name}`, () => {
      const hits = newHits(rule, files, base);
      if (bad) assert.notEqual(hits.length, 0);
      else assert.deepEqual(hits, []);
      for (const { path, line } of hits) assert.ok(path && line > 0);
    });
  }
}
