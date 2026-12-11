import assert from 'node:assert/strict';
import test from 'node:test';
import { checkUart, uartCounts } from './uart-counts.mjs';

const prefix = '启动\r\nwebgw: ready\r\n';
function capture(run, count, shutdown = 'm4-demo: ok\r\n', startup = prefix) {
  const data = Buffer.from(startup + run + shutdown);
  return uartCounts([data.subarray(0,1),data.subarray(1,5),data.subarray(5)], Buffer.byteLength(startup + run), count);
}
test('counts original UTF-8 and delimiters, including partial final lines', () => {
  const run = 'collection begin 0\r\ncollection end 0\n';
  const one = capture(run, 1, 'm4-demo: ok');
  assert.equal(one.bytes, Buffer.byteLength(prefix + run + 'm4-demo: ok'));
  assert.deepEqual([one.startup,one.runtime,one.shutdown,one.lines], [2,2,1,5]);
  const all = Array.from({length:16}, (_,i) => 'collection begin ' + i + '\ncollection end ' + i + '\n').join('');
  checkUart([one,capture(all,16)]);
});
test('lists all forbidden prefix counts and compares boot and shutdown separately', () => {
  const one = capture('', 1);
  const before = 'm4 demo {"kind":"model"}\n' + prefix;
  const after = 'm4 demo {"kind":"tool"}\nm4-demo: ok\n';
  const bad = capture('m4 demo {"kind":"handoff"}\nx bogus\nx bogus\ncollection begin 0\ncollection begin 0\ncollection end 16\n', 16, after, before);
  assert.deepEqual(bad.forbidden, {'m4 demo model':1,'m4 demo handoff':1,'x bogus':2,'collection begin':1,'collection end':1,'m4 demo tool':1});
  assert.throws(() => checkUart([one,bad]), /startup lines 2 vs 3\nshutdown lines 1 vs 2/);
});
