export { kernelFeatures } from '../linux.mjs';
export async function run(guest) {
  await guest.expectLine('linux-pty-namespace: derive, trial and two restores reopen independent terminal zero; user binding preserved');
  await guest.expectLine('linux-pty-namespace: ok');
}
