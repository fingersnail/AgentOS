import assert from 'node:assert/strict';
import { test } from 'node:test';
import { checkFunctions, inspectFunction } from './d53/transfer.mjs';

const ticks = ['lfence', 'rdtsc', 'shl $0x20,%rdx', 'or %rdx,%rax'];
const clock = ['add 0x38(%rsi),%rax', 'mov %rax,%r14', ...ticks, 'sub (%r14),%rax'];
const begin = [...ticks, 'mov %rax,0x10(%r15)'];
const end = [...ticks, 'mov %rax,0x18(%r15)'];
function read(ops) {
  const body = ops.map((op, i) => '  ' + i.toString(16) + ':  90    ' + op).join('\n');
  return inspectFunction('0 <transfer>:\n' + body, 'transfer');
}

test('clock.now reads the clock epoch with sampling off and on', () => {
  const ordinary = read(clock), sampling = read([...begin, ...clock, ...end]);
  assert.equal(ordinary.clock_reads, 1);
  assert.equal(checkFunctions(ordinary, sampling, false), 0);
  assert.equal(checkFunctions(ordinary, sampling, true), 2);
});

test('a stray or duplicated clock read and incomplete timed stores fail', () => {
  const ordinary = read(clock);
  assert.throws(() => checkFunctions(read([...clock, 'rdtsc']), null, false));
  assert.throws(() => checkFunctions(read([...clock, ...clock]), null, false));
  assert.throws(() => checkFunctions(ordinary, read([...clock, ...begin, ...begin]), false));
  assert.throws(() => checkFunctions(ordinary, read([...begin, ...clock, ...end, 'rdtsc']), true));
});

test('single-symbol kernels are assessed in the mode announced by the guest', () => {
  assert.equal(checkFunctions(read(['ret']), null, false), 0);
  assert.equal(checkFunctions(read([...begin, ...end]), null, true), 2);
  assert.throws(() => checkFunctions(read([...begin, ...end]), null, false));
  assert.throws(() => checkFunctions(read(['ret']), null, true));
});
