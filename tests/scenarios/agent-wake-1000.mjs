import assert from 'node:assert/strict';
import { identifier, one, ordered, readTrace } from '../m2-trace.mjs';

export const guestProbes = true;
export async function run(guest) {
  const trace = await readTrace(guest, 'agent-wake-1000');
  const setup = one(trace, 'subscribed');
  assert.equal(setup.sleepers, 1000);
  assert(Number.isSafeInteger(setup.resident_bytes) && setup.resident_bytes >= 0, 'missing measured resident size');
  identifier(setup.target, 'changed object');
  const subscribers = setup.subscribers.map(id => identifier(id, 'subscriber')).sort();
  assert(subscribers.length > 1 && subscribers.length < setup.sleepers);
  assert.equal(new Set(subscribers).size, subscribers.length);
  const resident = new Map();
  for (const sample of trace.filter(r => r.kind === 'sleeper-memory')) {
    assert.equal(sample.agents.length, sample.resident_bytes.length, 'unpaired sleeper memory samples');
    for (const [i, agent] of sample.agents.entries()) {
      identifier(agent, 'sleeping agent');
      assert(!resident.has(agent), 'duplicate sleeper memory sample');
      const bytes = sample.resident_bytes[i];
      assert(Number.isSafeInteger(bytes) && bytes >= 0, 'invalid resident bytes');
      resident.set(agent, bytes);
    }
  }
  assert.equal(resident.size, setup.sleepers, 'expected one memory sample per sleeping agent');
  assert(subscribers.every(agent => resident.has(agent)), 'subscriber missing from measured sleepers');
  const changes = trace.filter(r => r.kind === 'published');
  assert(changes.length >= 2, 'need repeated changes before delivery');
  assert.equal(new Set(changes.map(c => identifier(c.event, 'event'))).size, changes.length);
  for (const change of changes) {
    assert.equal(change.target, setup.target);
    assert.equal(change.event_kind, identifier(changes[0].event_kind, 'coalescible kind'));
    ordered(trace, setup, change);
  }
  const evicted = trace.filter(r => r.kind === 'evicted');
  const restored = trace.filter(r => r.kind === 'restored');
  const wakes = trace.filter(r => r.kind === 'wake');
  assert.deepEqual(restored.map(r => r.agent).sort(), subscribers, 'wrong restored agents');
  assert.deepEqual(wakes.map(r => r.agent).sort(), subscribers, 'extra, duplicate or missing wake');
  assert.equal(new Set(wakes.map(w => identifier(w.activity, 'Harness activity'))).size, subscribers.length);
  let maxLatency = 0n;
  for (const wake of wakes) {
    const out = evicted.find(r => r.agent === wake.agent);
    assert(out, 'subscriber was never swapped out');
    const back = restored.find(r => r.agent === wake.agent);
    assert.equal(identifier(out.state_hash, 'swapped state'), back.state_hash);
    for (const record of [out, back]) assert.match(record.duration_ns, /^(0|[1-9]\d*)$/);
    assert.equal(wake.events.length, 1, 'expected one coalesced event');
    assert(changes.some(change => change.event === wake.events[0]), 'delivery must come from this burst');
    assert.equal(wake.target, setup.target);
    assert.match(wake.latency_ns, /^(0|[1-9]\d*)$/, 'missing wake latency');
    const latency = BigInt(wake.latency_ns);
    if (latency > maxLatency) maxLatency = latency;
    for (const change of changes) {
      ordered(trace, out, change, back, wake);
      assert(BigInt(change.time_ns) <= BigInt(wake.time_ns), 'negative wake latency');
    }
  }
  const summary = one(trace, 'summary');
  assert.equal(summary.false_wakes, 0);
  assert.equal(summary.missed_wakes, 0);
  assert.equal(summary.loads, subscribers.length);
  assert(Number.isSafeInteger(summary.evictions) && summary.evictions >= subscribers.length &&
    summary.evictions <= setup.sleepers, 'invalid eviction count');
  assert.equal(summary.resident_before, setup.resident_bytes);
  assert.equal(summary.resident_after, [...resident.values()].reduce((sum, bytes) => sum + bytes, 0));
  assert(summary.resident_after < summary.resident_before, 'eviction did not reduce resident memory');
  assert.equal(summary.max_wake_ns, maxLatency.toString(), 'maximum differs from per-wake latency');
  assert.match(summary.eviction_ns, /^(0|[1-9]\d*)$/);
  assert.match(summary.load_ns, /^(0|[1-9]\d*)$/);
}
