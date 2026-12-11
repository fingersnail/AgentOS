import assert from 'node:assert/strict';
import {jsonLine, region, write, read} from './tools.mjs';

const levels = ['ERROR', 'WARNING', 'INFO'];

export function scanner(length, returnCounts = false) {
  const lines = ['.entry start', 'start:'];
  // r8 is the current candidate; r9 looks ahead without advancing it on a mismatch.
  for (const [index, token] of levels.entries()) {
    const next = 'next_' + token, scan = 'scan_' + token, skip = 'skip_' + token, done = 'done_' + token;
    lines.push('mov r8,0', scan + ':', 'mov r11,' + Math.max(0, length - token.length + 1),
      'cmp r8,r11', 'jae ' + done, 'mov r9,r8');
    for (const c of token) {
      lines.push('movb r10,[logs+r9]', 'mov r11,' + c.charCodeAt(0), 'cmp r10,r11', 'jne ' + next,
        'mov r11,1', 'add r9,r11');
    }
    const count = '[counts+' + index * 8 + ']';
    if (returnCounts) lines.push('add r' + (12 + index) + ',1');
    else lines.push('mov r10,' + count, 'mov r11,1', 'add r10,r11', 'mov ' + count + ',r10');
    lines.push('mov r8,r9', skip + ':', 'mov r11,' + length, 'cmp r8,r11', 'jae ' + done,
      'movb r10,[logs+r8]', 'mov r11,1', 'add r8,r11', 'mov r11,10', 'cmp r10,r11',
      'jne ' + skip, 'jmp ' + scan, next + ':', 'mov r11,1', 'add r8,r11', 'jmp ' + scan, done + ':');
  }
  if (returnCounts) lines.push('mov r8,r12', 'mov r9,r13', 'mov r10,r14');
  return [...lines, 'ret'].join('\n');
}

// Format the counters in the same invocation that scanned the log bytes.
function fileScanner(length) {
  const code = scanner(length, true).split('\n').slice(0, -4);
  const emit = text => [...Buffer.from(text)].flatMap(byte =>
    ['mov r11,'+byte, 'movb [work_result+r8],r11', 'add r8,1']);
  code.push('mov r8,0', ...emit('severity,count\n'));
  for (const [i,label] of levels.entries()) {
    code.push(...emit(label+','), 'mov r15,r8','mov r9,r'+(12+i), 'digits'+i+':',
      'mov r10,r9','div r9,10','mov r11,r9','imul r11,10','sub r10,r11','add r10,48',
      'movb [work_result+r8],r10','add r8,1','cmp r9,0','jne digits'+i,
      'mov r9,r8','sub r9,1','reverse'+i+':','cmp r15,r9','jae newline'+i,
      'movb r10,[work_result+r15]','movb r11,[work_result+r9]','movb [work_result+r15],r11',
      'movb [work_result+r9],r10','add r15,1','sub r9,1','jmp reverse'+i,
      'newline'+i+':',...emit('\n'));
  }
  return [...code,'ret'].join('\n');
}

export default function* logSummary(input, env, compact, fileInterface) {
  const files = jsonLine(input, '输入文件的名称与全文如下。\n');
  const bytes = Buffer.from(Object.entries(files).filter(([p]) => p.endsWith('.log'))
    .map(([, contents]) => contents + (contents.endsWith('\n') ? '' : '\n')).join(''));
  if (compact) {
    yield ['work.buffer', ['logs', bytes.toString(), Math.max(1, bytes.length)]];
    if (fileInterface) {
      yield ['work.run_file', ['count_levels', fileScanner(bytes.length), '/app/summary.csv', 128]];
      return yield* read('/app/summary.csv');
    }
    const counts = yield ['work.compute', ['count_levels', scanner(bytes.length, true)]];
    yield* write('/app/summary.csv', summary(i => counts[i]));
    return yield* read('/app/summary.csv');
  }
  yield* region(env, 'logs', Math.max(1, bytes.length));
  yield* region(env, 'counts', levels.length * 8);
  if (bytes.length) yield ['env.region.write', [env, 'logs', 0, [...bytes]]];
  const [hash] = yield ['stream.submit', [env, scanner(bytes.length)]];
  const [flow] = yield ['stream.create', [hash, env]];
  const [activity] = yield ['stream.start', [flow, env]];
  let position;
  do {
    // A repeated yield carries the parsed position that kept this activity running.
    [position] = yield ['stream.describe', [activity], position];
    assert.match(position, /活动已结束|继续。/, position);
  } while (!position.includes('活动已结束'));
  const [result] = yield ['env.region.read', [env, 'counts', 0, 24]];
  assert.equal(result.length, 24);
  const counts = Buffer.from(result);
  yield* write('/app/summary.csv', summary(i => counts.readBigUInt64LE(8 * i)));
  return yield* read('/app/summary.csv');
}

function summary(at) {
  return ['severity,count', ...levels.map((level, i) => level + ',' + at(i))].join('\n') + '\n';
}
