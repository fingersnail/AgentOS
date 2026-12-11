import assert from 'node:assert/strict';
export { kernelFeatures, linuxPaths as paths } from '../linux.mjs';

export async function runSequence(boot) {
  await boot('linux-libc', async guest => {
    // The built-in CSV program calls the initially unbound "clock" interface by name.
    const line = await guest.expectLine(/^linux-libc: \{/);
    const result = JSON.parse(line.slice('linux-libc: '.length));
    assert.equal(result.ring, 3);
    assert.equal(result.exit_code, 0);
    assert.equal(result.stdout, 'averages ready\n');
    await guest.expectLine('linux-libc: averages="A,15\\nB,8\\n"');
    await guest.expectLine('linux-libc: ok');
  });
}
