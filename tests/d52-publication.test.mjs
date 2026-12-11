import assert from 'node:assert/strict';
import test from 'node:test';
import { records } from './d52/scenarios.mjs';

test('a publication totals physical counters in its window and prefers explicit readings', async () => {
  const serial = [
    'agent.turn manifest_bytes 0 0 1 9 8192',
    'agent.turn manifest_bytes 0 0 12 15 96',
    'agent.turn manifest_bytes 0 0 16 19 32',
    'agent.turn manifest_bytes 0 0 25 31 2048',
    'agent.turn dirty_pages 0 0 17 18 9',
    'd52 value committed_dirty_pages 0',
    'd52 window 10 30',
    'test-d52-flow: ok',
  ];
  const readings = [];
  await records({
    async expectLine() { assert(serial.length); return serial.shift(); },
    observe(row) { if (row.startsWith('d52 value ')) readings.push(row); },
  });
  assert.deepEqual(readings.sort(), [
    'd52 value committed_dirty_pages 0',
    'd52 value manifest_bytes 128',
  ]);
});
