import assert from 'node:assert/strict';

export const guestProbes = true;
export const optionalEntry = true;
export const smp = 4;
const tasks = ['root', 'middle', 'tail', ...Array.from({ length: 8 }, (_, i) => 'I' + i)];

export function checkOrder(lines) {
  const modes = new Map();
  for (const line of lines) {
    const match = /^sched-policy: mode=(fifo|policy) hints=(\[.*\]) order=(\[.*\]) elapsed_ns=(\d+)$/.exec(line);
    assert(match, 'expected mode, accepted hints, completion order and elapsed_ns: ' + line);
    const [, mode, hints, order, elapsed] = match;
    assert(!modes.has(mode), 'duplicate trial ' + mode);
    assert(BigInt(elapsed) > 0n);
    const cpus = new Set();
    const completed = JSON.parse(order).map(item => {
      const run = /^(\w+)@([0-3])$/.exec(item);
      assert(run, 'invalid completion ' + item);
      cpus.add(Number(run[2]));
      return run[1];
    });
    assert.equal(cpus.size, smp);
    assert.deepEqual([...completed].sort(), [...tasks].sort(), 'workload changed');
    assert(completed.indexOf('root') < completed.indexOf('middle') && completed.indexOf('middle') < completed.indexOf('tail'));
    const priorities = new Map(JSON.parse(hints).map(item => {
      const hint = /^(\w+):(-?\d+)(?:@([0-3]))?$/.exec(item);
      assert(hint, 'invalid accepted hint ' + item);
      return [hint[1], Number(hint[2])];
    }));
    if (mode === 'fifo') {
      assert.equal(priorities.size, 0);
      assert.equal(completed[0], 'I0');
    } else {
      const root = priorities.get('root');
      assert(root > 0 && [...priorities].every(([name, p]) => name === 'root' || p < root));
      assert.equal(completed[0], 'root', 'policy must dispatch the dependency before independent work');
    }
    modes.set(mode, completed.indexOf('tail'));
  }
  assert.equal(modes.size, 2, 'both FIFO and policy trials must finish');
  assert(modes.get('policy') < modes.get('fifo'), 'policy did not complete the dependency chain earlier');
}

export async function run(guest) {
  const lines = await guest.serialMatching(/^sched-policy:/);
  assert.equal(lines.pop(), 'sched-policy: ok');
  checkOrder(lines);
}
