import { echoSequence } from '../connection-echo.mjs';

export const memoryMiB = 1024;
export const smp = 2;
export const runSequence = echoSequence('tcp');
