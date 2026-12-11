import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { promisify } from 'node:util';
import { ScenarioSkipped } from '../qemu.mjs';

const exec = promisify(execFile);
const plain = 'stream_direct_transfer';
const timed = plain + '_timed';

export function inspectFunction(disassembly, symbol) {
  if (!disassembly.includes('<' + symbol + '>:')) return null;
  const bytes = [];
  const ops = [];
  for (const line of disassembly.split('\n')) {
    const m = /^\s*[a-f0-9]+:\s+((?:[a-f0-9]{2} )+)\s*(\S[^#]*)/.exec(line);
    if (!m) continue;
    bytes.push(Buffer.from(m[1].replaceAll(' ', ''), 'hex'));
    ops.push(m[2].trim().replace(/\s+/g, ' '));
  }
  const code = Buffer.concat(bytes);
  assert(code.length, 'empty disassembly for ' + symbol);
  let reads = 0, clockReads = 0;
  const traceStores = [];
  for (const [i, op] of ops.entries()) {
    if (op !== 'rdtsc') continue;
    reads++;
    if (ops[i - 1] !== 'lfence' || ops[i + 1] !== 'shl $0x20,%rdx' || ops[i + 2] !== 'or %rdx,%rax') continue;
    // A word call loads its clock descriptor, then subtracts that clock's epoch.
    // Measurement stamps store the combined ticks into the transfer trace instead.
    if (ops[i - 3] === 'add 0x38(%rsi),%rax' && ops[i - 2] === 'mov %rax,%r14' && ops[i + 3] === 'sub (%r14),%rax') {
      clockReads++;
    } else if (ops[i + 3] === 'mov %rax,0x10(%r15)') {
      traceStores.push('begin');
    } else if (ops[i + 3] === 'mov %rax,0x18(%r15)') {
      traceStores.push('end');
    }
  }
  return { symbol, bytes: code.length, sha256: createHash('sha256').update(code).digest('hex'),
    clock_reads: clockReads, diagnostic_reads: reads - clockReads, trace_stores: traceStores };
}

export function checkFunctions(ordinary, instrumented, timingEnabled) {
  const selected = timingEnabled && instrumented ? instrumented : ordinary;
  assert(ordinary.clock_reads <= 1, 'duplicate clock.now read in ordinary transfer');
  if (instrumented || !timingEnabled) {
    assert.equal(ordinary.diagnostic_reads, 0, '测量关闭时原生转移仍含诊断 rdtsc');
  }
  // When one function serves both modes, the guest timing flag selects its contract.
  const sampling = instrumented ?? (timingEnabled ? ordinary : null);
  if (sampling) {
    assert.equal(sampling.clock_reads, ordinary.clock_reads, 'clock.now differs across transfer variants');
    assert.deepEqual(sampling.trace_stores, ['begin', 'end'], 'missing transfer timestamp stores');
    assert.equal(sampling.diagnostic_reads, 2, 'unexpected transfer timestamp read');
  }
  return selected.diagnostic_reads;
}

export async function inspectTransfer(kernel, guest) {
  const line = await guest.expectLine(/^d53 stream-timing [01]$/);
  if (!kernel) throw new ScenarioSkipped('前提未满足，原生转移反汇编需要指定 --kernel ELF');
  const timing = line.endsWith('1');
  const functions = await Promise.all([plain, timed].map(async symbol => {
    const { stdout } = await exec('objdump', ['-d', '-w', '--disassemble=' + symbol, kernel]);
    return inspectFunction(stdout, symbol);
  }));
  const [ordinary, instrumented] = functions;
  if (!ordinary) throw new ScenarioSkipped('前提未满足，ELF 缺少 ' + plain);
  const selected = timing && instrumented ? instrumented : ordinary;
  guest.observe('d53 transfer ' + JSON.stringify({ ...selected, timing, functions: functions.filter(Boolean) }));
  const stamps = checkFunctions(ordinary, instrumented, timing);
  guest.observe('d53 value rdtsc_instructions ' + stamps);
}
