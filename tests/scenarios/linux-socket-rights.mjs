export { kernelFeatures } from '../linux.mjs';
import { compatSequence } from '../compat-linux.mjs';

export const smp = 2;
export const programFiles = true;
export const runSequence = compatSequence('socket-rights');
