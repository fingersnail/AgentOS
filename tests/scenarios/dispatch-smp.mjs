import assert from 'node:assert/strict';
import { identifier, one, ordered, readTrace, same } from '../m2-trace.mjs';

export const guestProbes = true;
export const smp = 4;

export function run(guest) { return checkDispatch(guest, smp); }

export async function checkDispatch(guest, cpus) {
  const trace = await readTrace(guest, 'dispatch-smp');
  const wait = one(trace, 'wait');
  const finish = one(trace, 'dependency-finished');
  const released = one(trace, 'released');
  assert.notEqual(identifier(wait.activity, 'waiter'), identifier(wait.on, 'dependency'));
  assert.equal(finish.activity, wait.on);
  same(wait, released, 'activity', 'on');
  ordered(trace, wait, finish, released);
  const dispatches = trace.filter(r => r.kind === 'dispatch');
  for (const r of dispatches) {
    identifier(r.activity, 'dispatched activity');
    assert(Number.isInteger(r.cpu) && r.cpu >= 0 && r.cpu < cpus, 'dispatch outside requested vCPUs: ' + r.cpu);
  }
  const observed = [...new Set(dispatches.map(r => r.cpu))];
  assert(observed.length, 'no dispatched activity');
  assert(cpus === 1 || observed.length >= 2, 'all activities ran on one CPU');
  assert(dispatches.some(r => r.activity === finish.activity && trace.indexOf(r) < trace.indexOf(finish)));
  const waiterRuns = dispatches.filter(r => r.activity === wait.activity);
  assert(waiterRuns.some(r => trace.indexOf(r) < trace.indexOf(wait)));
  assert(waiterRuns.some(r => trace.indexOf(r) > trace.indexOf(released)));
  assert(!waiterRuns.some(r => trace.indexOf(r) > trace.indexOf(wait) && trace.indexOf(r) < trace.indexOf(released)),
    'waiting activity dispatched before release');
  return observed;
}
