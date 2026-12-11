import assert from 'node:assert/strict';

export const guestProbes = true, smp = 8, timeoutSeconds = 60;
export const paths = ['components/stream', 'components/objects', 'tests/guest-probes'];
export async function runSequence(boot) {
  await boot('test-graph-order', async guest => {
    for (const stage of [0, 1, 2]) await guest.expectLine('graph stage ' + stage + ' shared=8 private=8');
    const ids = new Set();
    for (let i = 0; i < 9; i++) ids.add(await guest.expectLine(/^graph receipt \S+[~_][0-9a-f]{32}$/));
    assert.equal(ids.size, 9, 'each shared or private graph has its own identity');
  });
}
