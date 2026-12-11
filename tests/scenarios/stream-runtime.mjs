import assert from 'node:assert/strict';
import { identifier, one, readTrace } from '../m2-trace.mjs';

export async function run(guest) {
  const completed = one(await readTrace(guest, 'stream-runtime'), 'completed');
  identifier(completed.activity, 'repaired stream activity');
  const events = ['missing', 'fault', 'end'].map(field => identifier(completed[field], field));
  assert.equal(new Set(events).size, 3, 'expected distinct missing-code, fault and completion events');
  // The saved numerator is 10 + 2 and the repaired divisor is 3.
  assert.equal(completed.result, 4);
}
