import assert from 'node:assert/strict';

export async function run(guest) {
  const pattern = /^domain-shared-exec: spaces=(\d+) private_frame_bytes=(\d+) shared_frame_bytes=(\d+) write_fault=true final_pin=released$/;
  const [spaces, privateBytes, sharedBytes] = pattern.exec(await guest.expectLine(pattern)).slice(1).map(Number);
  assert.equal(spaces, 32);
  assert.equal(privateBytes - sharedBytes, spaces * 4096, 'one shared executable frame replaces one frame per address space');
}
