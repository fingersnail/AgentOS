export { kernelFeatures, linuxPaths as paths } from '../linux.mjs';

export async function runSequence(boot) {
  await boot('linux-closed-paths', guest => guest.expectLine('linux-closed-paths: ok'));
}
