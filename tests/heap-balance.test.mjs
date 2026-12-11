import assert from 'node:assert/strict';
import test from 'node:test';
import { checkHeap } from './scenarios/heap-balance.mjs';

test('live allocations must coexist and all live accounting must return to its starting value', () => {
  const requested = 8 * [1, 15, 64, 96, 255, 513, 1024, 2049, 4096, 8193].reduce((a, b) => a + b);
  const before = [128, 24, 8000, 4096];
  const live = [128 + requested, 24, 8000 + requested, 200000];
  const after = [128, 24, 8000, 16384];
  const check = (peak, end) => checkHeap([before, peak, end], 8, 10, requested);
  check(live, after);
  assert.throws(() => check([128, 24, 8000, 4096], after), /live requested bytes/);
  for (const field of [0, 1, 2]) {
    const leaked = [...after];
    leaked[field] += 1;
    assert.throws(() => check(live, leaked), /return to baseline/);
  }
});
