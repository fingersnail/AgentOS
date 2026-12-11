import assert from 'node:assert/strict';
import { demoBoot, visit } from '../demo.mjs';

export const network = true;
export const optionalEntry = true;
export const timings = true;
export const paths = ['agents', 'components/webgw', 'components/stream', 'components/env', 'components/model',
  'runtime/harness', 'iface/display', 'iface/measure', 'components/measure', 'docs/protocols/measure.md',
  'tests/demo.mjs', 'tests/demo-timing.mjs', 'tests/model-scripts/demo.mjs'];

export async function runSequence(boot, { measureTimings }) {
  const first = await demoBoot(boot, visit, measureTimings);
  const second = await demoBoot(boot, visit, measureTimings);
  assert.deepEqual(second.values, first.values, 'independent trials produced different chart values');
  return [...first.timings, ...second.timings];
}
