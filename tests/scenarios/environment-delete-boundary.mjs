export const guestProbes = true;
export const paths = ['components/env', 'components/stream', 'components/objects', 'tests/guest-probes'];
export async function runSequence(boot) {
  await boot('test-delete-boundary', async guest => {
    guest.observe(await guest.expectLine(/^delete boundary slot=\d+ prefix=7 resumed=42$/));
  });
}
