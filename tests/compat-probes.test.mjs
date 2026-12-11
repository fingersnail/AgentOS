import assert from 'node:assert/strict';
import test from 'node:test';
import { checkProbe } from './compat-probes.mjs';

test('Linux probe retains readings and checks guest status, data loss and the specific completed mode', () => {
  const row = { status: 0, dropped: 0, bytes: [...Buffer.from('reading pages=9\nok sparse\n')] };
  const readings = [];
  checkProbe(row, 'sparse', s => readings.push(s));
  assert.deepEqual(readings, ['reading pages=9']);
  for (const change of [{ status: 139 }, { dropped: 1 }, { bytes: [...Buffer.from('ok zero\n')] }]) {
    assert.throws(() => checkProbe({ ...row, ...change }, 'sparse', () => {}));
  }
});
