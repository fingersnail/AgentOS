import assert from 'node:assert/strict';
import { identifier, one, ordered, readTrace, same } from '../m2-trace.mjs';

export async function run(guest) {
  const trace = await readTrace(guest, 'stream-checkpoint');
  const loop = one(trace, 'loop-running');
  const timer = one(trace, 'timer');
  const paused = one(trace, 'checkpoint-yield');
  const other = one(trace, 'other-completed');
  const resumed = one(trace, 'loop-resumed');
  identifier(loop.activity, 'loop activity');
  assert.equal(loop.cpu, 0);
  for (const stage of [timer, paused, resumed]) same(loop, stage, 'activity', 'cpu');
  identifier(paused.frame, 'checkpoint frame');
  identifier(paused.pc, 'checkpoint instruction');
  same(paused, resumed, 'frame', 'pc');
  same(loop, other, 'cpu');
  assert.notEqual(identifier(other.activity, 'bounded activity'), loop.activity);
  ordered(trace, loop, timer, paused, other, resumed);
}
