export { kernelFeatures } from '../linux.mjs';
import { linuxPaths, linuxSequence } from '../linux.mjs';

export const optionalEntry = true;
export const programFiles = true;
export const paths = linuxPaths;
export const runSequence = linuxSequence('linux-busybox');
