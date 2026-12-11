import assert from 'node:assert/strict';

export const optionalEntry = true;
export const smp = 4;
export const paths = ['base/src/domain', 'iface/domain', 'docs/protocols/domain.md'];

export async function run(guest) {
  const lines = await guest.serialMatching(/^domain-smp: /);
  assert.equal(lines.pop(), 'domain-smp: ok');
  assert.equal(lines.pop(), 'domain-smp: migrated=1->3 fpu=66 remapped=153 isolated=23');
  const cpus = lines.map(line => {
    const match = /^domain-smp: cpu=([1-3]) old=66 after_unmap=fault present=false$/.exec(line);
    assert(match, 'unexpected cross-CPU result: ' + line);
    return Number(match[1]);
  });
  assert.deepEqual(cpus.sort(), [1, 2, 3], 'every remote CPU must observe the unmapped page');
}
