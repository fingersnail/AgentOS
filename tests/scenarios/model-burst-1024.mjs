import { loadSequence } from '../model-load.mjs';

export const diskMiB = 128;
export const memoryMiB = 512;
export const runSequence = loadSequence(1024, 16, false);
