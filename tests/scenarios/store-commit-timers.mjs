import assert from 'node:assert/strict';
export { guestProbes, diskMiB, memoryMiB } from '../commit-probes.mjs';
export const timeoutSeconds = 60;
export const smp = 4;
export const paths = ['tests/guest-probes/src/storage.rs', 'components/activity', 'components/objstore'];

export async function runSequence(boot) {
  await boot('test-commit-timers', async guest => {
    const lines = [];
    let stage = 'boot';
    try {
      for (;;) {
        const line = await guest.expectLine(/^(?:timer-stage |tool-expiry |test-commit-timers: ok$)|panicked at/);
        if (line === 'test-commit-timers: ok') break;
        assert(!line.includes('panicked at'), line);
        if (line.startsWith('timer-stage ')) stage = line.slice('timer-stage '.length);
        else lines.push(line);
        guest.observe(line);
      }
    } catch (error) {
      throw new Error(`timer stage ${stage}, received ${lines.length} expiry records: ${error.message}`);
    }
    const seen = new Set();
    const samples = lines.map(line => {
      const [, id, due, resume] = line.split(' ').map(Number);
      assert(Number.isInteger(id) && id >= 0 && id < 8 && !seen.has(id), line);
      assert(due > 0 && resume >= due, line);
      seen.add(id);
      return resume - due;
    }).sort((a, b) => a - b);
    assert.equal(seen.size, 8, 'each timer must resume once');
    guest.observe('timer lateness ns ' + JSON.stringify({samples, p50: samples[3], p99: samples[7]}));
  });
}
