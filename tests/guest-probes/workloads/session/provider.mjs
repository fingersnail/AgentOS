import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {region} from '../terminal/tools.mjs';

const source = readFileSync(new URL('./transform.stream', import.meta.url), 'utf8');

export default function* session(input, env) {
  yield* region(env, 'values', 48000 * 8);
  yield* region(env, 'increment', 8);
  const [entry] = yield ['stream.submit', [env, source]];
  const [flow] = yield ['stream.create', [entry, env]];
  let sum;
  for (let step = 0; step <= 20; step++) {
    const [activity] = yield ['stream.start', [flow, env], step];
    let bytes;
    do {
      [bytes] = yield ['stream.frame.read', [activity], step];
    } while (bytes === null); // The scheduler can still own this child's frame.
    const frame = Buffer.from(bytes);
    assert.equal(frame.length, 192, "invalid stream register frame length");
    assert.equal(frame.readBigUInt64LE(8), BigInt(step), 'incorrect resident step');
    sum = frame.readBigUInt64LE();
  }
  return String(sum);
}

// Materialize the fixed plan for the direct receiving Agent. The guest resolves
// these references from actual tool results, then waits for each launched child.
export function directPlan() {
  const plan = [], generator = session('', '$env');
  let result;
  for (;;) {
    const {done, value} = generator.next(result);
    if (done) return plan;
    const [name, args, step] = value;
    const save = {'stream.submit': '$entry', 'stream.create': '$flow', 'stream.start': '$activity'}[name];
    plan.push({name, args, save, step});
    if (name === 'stream.frame.read') {
      const frame = Buffer.alloc(192);
      frame.writeBigUInt64LE(BigInt(step), 8);
      result = [frame];
    } else {
      result = [save ?? 0];
    }
  }
}
