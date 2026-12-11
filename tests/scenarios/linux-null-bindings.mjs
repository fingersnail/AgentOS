export { kernelFeatures } from '../linux.mjs';
export async function run(guest) {
  await guest.expectLine('linux-null-bindings: shared and trial forks and restore preserve null; user binding wins');
  await guest.expectLine('linux-null-bindings: ok');
}
