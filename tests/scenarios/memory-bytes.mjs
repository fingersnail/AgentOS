export { kernelFeatures } from '../linux.mjs';
import { compatSequence } from '../compat-linux.mjs';

export const guestProbes = true;
export const programFiles = true;
export const memoryMiB = 512;
export const timeoutSeconds = 120;
export const paths = ['base/src/memops.rs', 'base/src/memops.S', 'components/linux', 'tests/fixtures/linux', 'tests/guest-probes'];
export async function runSequence(boot, options) {
  await boot('test-memory-bytes', async guest => {
    for (const length of [0, 1, 63, 64, 4095, 4096, 65537, 2 << 20]) {
      await guest.expectLine('memory-bytes ' + length + ' 4');
    }
  });
  await compatSequence('memory')(boot, options);
}
