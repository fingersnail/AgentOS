import { checkNotifications } from '../commit-probes.mjs';
export { guestProbes, smp, diskMiB, memoryMiB, timeoutSeconds } from '../commit-probes.mjs';
export const paths = ['components/event', 'components/objstore', 'components/objects', 'tests/guest-probes', 'tests/commit-probes.mjs'];

export async function runSequence(boot) {
  await boot('test-commit-notify', async guest => {
    const rows = [];
    for (;;) {
      const line = await guest.expectLine(/^(?:commit |subscription |notice |notices-end |.*panicked at )/, { reportMatch: false });
      guest.observe(line);
      if (/^notices-end \d+$/.test(line)) break;
      if (line.includes('panicked at')) throw new Error(line);
      rows.push(line);
    }
    checkNotifications(rows);
  });
}
