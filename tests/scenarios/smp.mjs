import assert from 'node:assert/strict';

export const smp = 4;

export async function run(guest) {
  await guest.expectLine('agent-os: x86_64 scenario=smp');
  const cpus = [];
  for (;;) {
    const line = await guest.expectLine(/^smp: (?:wake from=0 run=\d+|ok)$/);
    if (line === 'smp: ok') break;
    cpus.push(Number(line.slice(line.lastIndexOf('=') + 1)));
  }
  assert.deepEqual(cpus.sort((a, b) => a - b), [0, 1, 2, 3], 'unexpected set of actual carrier CPUs');
}
