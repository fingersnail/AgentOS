import assert from 'node:assert/strict';
import { run as example } from './stream-example.mjs';

export const smp = 4;
export const paths = ['components/stream', 'components/env', 'components/activity', 'tests/scenarios/stream-example.mjs'];
export async function runSequence(boot) {
  const trials = [];
  for (let n = 0; n < 4; n++) trials.push(await boot('stream-example', g => example(g, smp)));
  assert(trials.some(t => t.binder !== t.resumed), 'no observed cross-CPU binding fill and retry in four trials: ' + JSON.stringify(trials));
}
