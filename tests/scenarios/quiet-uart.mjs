import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { workerToolbox } from '../host/agents/worker-toolbox.mjs';
import { fixedBatch } from '../fixed-chat.mjs';
import { guestModelPort } from '../guest-model.mjs';
import { checkUart, uartCounts } from '../uart-counts.mjs';
export const paths = ['tests/host/agents/worker-toolbox.mjs', 'agents/install', 'components/measure', 'components/webgw', 'tests/qemu.mjs', 'tests/uart-counts.mjs'];
export const network = true, programFiles = true;
export const smp = 4, memoryMiB = 768, diskMiB = 256, timeoutSeconds = 360;

function* collect(answer) {
  let response = yield ['shell_run', ['printf ' + answer, 30000, 60000, false]];
  const id = response.activity;
  if (response.state === 'running') response = yield ['shell_output', [id, 0, true]];
  assert.equal(response.activity, id);
  assert.equal(response.state, 'completed');
  assert.equal(response.exit_code, 0);
  assert.equal(response.text, answer);
  assert.equal(response.truncated, false);
  return answer;
}

export async function runSequence(boot, {directory}) {
  const files = await workerToolbox(directory);
  const results = [], errors = [];
  for (const tasks of [1, 16]) {
    const chunks = [];
    let total = 0, quitAt = null, observe;
    const capture = async (phase, run, options) => {
      const config = join(directory, 'quiet.cfg');
      await writeFile(config, 'MODEL_BASE_URL=http://10.0.2.2:' + guestModelPort.getStore() +
        '/v1\nMODEL_NAME=mock\nGATEWAY_TRACE=0\n');
      return boot(phase, guest => {
        observe = guest.observe;
        return run({...guest, sendLine(line) {
          if (line === 'quit') quitAt = total;
          return guest.sendLine(line);
        }});
      }, {...options, config, onUart(chunk) {
        const bytes = Buffer.from(chunk);
        total += bytes.length;
        chunks.push(bytes);
      }});
    };
    try {
      const cases = Array.from({length:tasks}, (_,i) => {
        const expected = 'uart-' + i;
        return {title:'为本次验收新建专职承接者，输出 ' + expected, expected, recipe:collect(expected)};
      });
      // Include router decisions when measuring UART traffic across roles.
      const route = (_request, role, task) => ({text:JSON.stringify(role === 'steward'
        ? {candidates:[]} : {create:{responsibility:'串口验收 ' + task.id}, environment:'program'})});
      await fixedBatch(capture, cases, {files, route, afterGateway(guest, finished) {
        for (const task of finished) {
          assert.deepEqual(new Set(task.calls.map(call => call.role)), new Set(['steward','router','worker']));
          assert(task.outcomes.some(result => result.tool === 'shell_run'));
        }
      }});
    } catch (err) { errors.push(tasks + ' tasks: ' + err.message); }
    const result = uartCounts(chunks, quitAt, tasks);
    observe?.('D48 UART ' + JSON.stringify(result));
    results.push(result);
  }
  try { checkUart(results); } catch (err) { errors.push(err.message); }
  if (errors.length) throw new Error(errors.join('\n'));
}
