import assert from 'node:assert/strict';

export const smp = 4;
export async function run(guest) {
  const pattern = /^domain-threads: cpus=(0x[0-9a-f]+) peak=(\d+) munmap_ack=(0x[0-9a-f]+) user_nmi=(0x[0-9a-f]+) faults=(0x[0-9a-f]+) tls_and_stacks=(\d+) remapped=(\d+)$/;
  const values = pattern.exec(await guest.expectLine(pattern)).slice(1).map(Number);
  const [cpus, peak, ack, , faults, stacks, remapped] = values;
  assert.deepEqual([cpus, peak, ack, faults, stacks, remapped], [15, 4, 15, 15, 4, 4]);
  await guest.expectLine('domain-threads: ok');
}
