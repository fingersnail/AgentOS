import assert from 'node:assert/strict';
import test from 'node:test';
import { checkDelivery, sampleSeeds } from './smp-scenarios.mjs';

test('per-receiver order detects swapped groups even with identical fanout counts', () => {
  const params = { agents: 32, fanout: 8, events: 12, burst: 1, rate: 1000, subscriptions: 2 };
  const rows = [{ kind: 'sleep', sleeping: 32, registered: 64 }];
  for (let group = 0; group < params.events; group++) {
    rows.push({ kind: 'published', group, copies: 1, time_ns: group });
    const start = group % 4 * 8;
    for (let agent = start; agent < start + 8; agent++) rows.push({ kind: 'wake', group, agent, time_ns: 12 + group });
  }
  const batch = () => [...rows.map(r => 'm5 record ' + JSON.stringify(r)), 'm5 end ' + JSON.stringify({
    case: 'q2-agents', params, seed: 0, channel: 'serial', count: rows.length, lost: 0,
  }), 'bench-q2: ok'];
  assert.equal(checkDelivery(batch(), 0), 96);
  const receiver = rows.filter(r => r.kind === 'wake' && r.agent === 0);
  [receiver[0].group, receiver[1].group] = [receiver[1].group, receiver[0].group];
  assert.throws(() => checkDelivery(batch(), 0), /receiver 0/);
});

test('reported seeds replay exactly, including the unsigned 32-bit boundary', () => {
  const generated = sampleSeeds();
  assert.equal(generated[0], 17);
  assert.equal(new Set(generated).size, 3);
  assert.deepEqual(sampleSeeds(generated.join(',')), generated);
  assert.deepEqual(sampleSeeds('0,4294967295'), [0, 4294967295]);
  assert.throws(() => sampleSeeds('17,'), /unsigned/);
});
