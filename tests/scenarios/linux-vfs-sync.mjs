export { kernelFeatures } from '../linux.mjs';
export async function run(guest) {
  await guest.expectLine('linux-vfs-sync: buffered write, truncate, wait publication, fatal/cancel rollback and periodic output ok');
  await guest.expectLine('linux-vfs-sync: ok');
}
