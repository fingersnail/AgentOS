import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { one, ordered } from '../m2-trace.mjs';

const decoder = fileURLToPath(new URL('../../tools/decode-measure.py', import.meta.url));

export const guestProbes = true;

export async function run(guest) {
  await guest.expectLine('echo from A');
  await guest.expectLine('smoke: ok');
  const capture = [await guest.expectLine('measure begin')];
  do { capture.push(await guest.expectLine(/^measure /)); }
  while (!/^measure end \d+$/.test(capture.at(-1)));
  await guest.expectLine('measure-echo: ok');
  const timeline = JSON.parse(execFileSync('python3', [decoder], {
    input: capture.join('\n') + '\n', encoding: 'utf8', timeout: 5000,
  }));
  assert(Object.values(timeline.lost_by_cpu).every(count => count === 0), 'measurement buffer lost samples');
  const { records } = timeline;
  const states = records.filter(r => r.kind.startsWith('activity.state.'));
  const starts = states.filter(r => r.kind === 'activity.state.created');
  assert.equal(starts.length, 2, 'expected the two echo activities');
  assert.equal(states.length, 8, 'expected four states for each echo activity');
  assert.equal(new Set(starts.map(r => r.activity?.id)).size, 2);
  assert.equal(new Set(starts.map(r => r.object?.id)).size, 2, 'expected A and B');

  const produced = new Map(records.filter(r => r.kind === 'event.produced' && r.object?.kind === 'event')
    .map(r => [r.object.id, r]));
  const turns = [];
  for (const start of starts) {
    assert.equal(start.activity?.kind, 'activity');
    assert.equal(start.object?.kind, 'agent');
    const life = states.filter(r => r.activity?.id === start.activity.id);
    assert.deepEqual(life.map(r => r.kind), ['activity.state.created', 'activity.state.ready',
      'activity.state.running', 'activity.state.completed']);
    for (const state of life) {
      assert.deepEqual(state.object, start.object, 'activity owner changed');
      assert.equal(state.cpu, 0);
    }
    // A state sample names its notification. Its produced event names the
    // input that started this activity, even when the sample predates notification export.
    assert.equal(start.cause?.kind, 'event');
    const notification = produced.get(start.cause.id);
    assert.deepEqual(notification?.activity, start.activity, 'missing activity creation notification');
    assert.equal(notification.cause?.kind, 'event', 'missing input event for activity');
    const input = produced.get(notification.cause.id);
    assert(input, 'missing production of the input event');
    const related = records.filter(r => r.cause?.kind === 'event' && r.cause.id === input.object.id);
    const match = one(related, 'event.matched');
    const delivery = one(related, 'event.delivered');
    assert.equal(match.object?.kind, 'subscription');
    assert.deepEqual(delivery.object, start.object, 'input delivered to a different agent');
    ordered(records, input, match, delivery, ...life);
    turns.push({ input, activity: start.activity, running: life[2], completed: life[3] });
  }
  const [first, second] = turns;
  assert.notEqual(first.input.object.id, second.input.object.id);
  assert.deepEqual(second.input.cause, first.activity, 'echo reply must come from the first activity');
  ordered(records, first.running, second.input, first.completed);
}
