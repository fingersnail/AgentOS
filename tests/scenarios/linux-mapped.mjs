export { kernelFeatures } from '../linux.mjs';
export const smp = 2;
export async function run(guest) {
  for (const result of [
    'wait, msync, fsync, munmap, exit and bounded file aliases ok',
    'preemption and cancellation preserve committed bytes',
    'trial first write materializes only the private object',
    'read-only snapshot refresh and private COW ok',
    'borrow wait interrupted by signal and resumed on munmap while holder alive',
    'external reader sees commit, writer gets EBUSY, mapping waits for owner',
    'six snapshots during two-page guest writes each restored one complete write',
    'promoted ordinary file and hard link isolated in shared fork, trial and two restores',
    'six promoted ordinary file snapshots restored complete two-page writes',
  ]) await guest.expectLine('linux-mapped: ' + result);
  await guest.expectLine('linux-mapped: ok');
}
