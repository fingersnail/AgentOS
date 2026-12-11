import assert from 'node:assert/strict';

export const guestProbes = true;
export const smp = 1;
export const paths = ['components/activity', 'runtime/agent', 'tests/guest-probes/src/ready.rs'];

export async function runSequence(boot) {
  await boot('test-ready-fifo', async guest => {
    const lines = await guest.serialMatching(/^fifo (ready|start) |^test-ready-fifo: ok$/);
    const order = [5, 1, 7, 2, 4, 0, 6, 3];
    assert.deepEqual(lines, [...order.map(i => 'fifo ready ' + i),
      ...order.map(i => 'fifo start ' + i + ' 0'), 'test-ready-fifo: ok']);
    guest.observe('ready and harness start order ' + order.join(' '));
  });
}
