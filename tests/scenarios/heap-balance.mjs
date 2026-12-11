import assert from 'node:assert/strict';

export const guestProbes = true;
export const smp = 8;
export const paths = ['base/src/heap', 'base/src/memory', 'tests/guest-probes'];

export function checkHeap(samples, carriers, count, requested) {
  assert.equal(carriers, 8, 'concurrent carrier count');
  assert.equal(count, 10, 'blocks per carrier');
  assert.equal(requested, 8 * (1 + 15 + 64 + 96 + 255 + 513 + 1024 + 2049 + 4096 + 8193));
  const [before, live, after] = samples;
  assert(live[0] - before[0] >= requested, 'live requested bytes missing from heap accounting');
  assert.deepEqual(after.slice(0, 3), before.slice(0, 3), 'live heap, frame and total bytes must return to baseline');
}

export async function runSequence(boot) {
  await boot('test-heap-balance', async guest => {
    const samples = [];
    for (const phase of ['before', 'live', 'after']) {
      const line = await guest.expectLine(new RegExp('^heap-balance ' + phase + ' (?:[0-9]+ ){3}[0-9]+$'));
      guest.observe(line);
      samples.push(line.split(' ').slice(2).map(Number));
    }
    const line = await guest.expectLine(/^heap-end \d+ \d+ \d+$/);
    guest.observe(line);
    checkHeap(samples, ...line.split(' ').slice(1).map(Number));
  });
}
