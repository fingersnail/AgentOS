import { sessionSequence } from '../commit-probes.mjs';
export { guestProbes, smp, diskMiB, memoryMiB, timeoutSeconds } from '../commit-probes.mjs';
export const paths = ['components/stream', 'components/env', 'components/objstore', 'components/objects', 'tests/guest-probes', 'tests/commit-probes.mjs'];
export const programFiles = true;
export const runSequence = sessionSequence(64);
