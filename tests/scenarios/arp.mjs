import assert from 'node:assert/strict';

export async function run(guest) {
  await guest.expectLine('agent-os: x86_64 scenario=arp');
  const reply = /^arp: 10\.0\.2\.2 at \[([0-9a-f]{2}(?:, [0-9a-f]{2}){5})\], irq=([1-9]\d*)$/i;
  const [, address] = reply.exec(await guest.expectLine(reply));
  const mac = Buffer.from(address.replaceAll(', ', ''), 'hex');
  assert(mac.some(byte => byte !== 0) && (mac[0] & 1) === 0, 'gateway must have a unicast MAC');
  await guest.expectLine('arp: ok');
}
