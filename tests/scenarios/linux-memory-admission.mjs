export { kernelFeatures } from '../linux.mjs';

export const paths = ['base/src/memory', 'base/src/memory.rs', 'base/src/domain',
  'components/linux', 'components/env/src/snapshot.rs', 'iface/platform'];
export const memoryMiB = 4096, smp = 8, timeoutSeconds = 180;

export async function runSequence(boot) {
  await boot('linux-memory-admission', async guest => {
    guest.observe(await guest.expectLine(/linux ENOMEM activity=.* operation=syscall detail=9/));
    guest.observe(await guest.expectLine(/sessions=32 ENOMEM=1 peers_checked=31 recovered=1 cpus=8 /));
    await guest.expectLine('linux-memory-admission: ok');
  });
}
