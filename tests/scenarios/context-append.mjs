import { seriesSequence } from '../incremental-probes.mjs';
export const guestProbes = true, programFiles = true, diskMiB = 128, timeoutSeconds = 180;
export const paths = ['components/context', 'tests/guest-probes/src/incremental.rs', 'tests/incremental-probes.mjs'];
export const runSequence = seriesSequence('test-context-append', 'context append ns', 'context bytes');
