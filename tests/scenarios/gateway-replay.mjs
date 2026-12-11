import { seriesSequence } from '../incremental-probes.mjs';
export const guestProbes = true, programFiles = true, diskMiB = 256, memoryMiB = 512, timeoutSeconds = 600;
export const paths = ['components/webgw', 'tests/guest-probes/src/incremental.rs', 'tests/incremental-probes.mjs'];
export const runSequence = seriesSequence('test-gateway-replay', 'gateway ns');
