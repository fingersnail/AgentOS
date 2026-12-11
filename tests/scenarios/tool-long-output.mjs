import assert from 'node:assert/strict';
import { workerToolbox } from '../host/agents/worker-toolbox.mjs';
import { fixedBatch } from '../fixed-chat.mjs';
export { paths } from '../tool-roundtrips.mjs';
export const network = true, programFiles = true;
export const memoryMiB = 512, diskMiB = 128, timeoutSeconds = 180;

export function* readOutput() {
  const expected = Buffer.from(Array.from({length:8192}, (_,i) => i.toString(16).padStart(4,'0')).join(''));
  const command = '/bin/busybox awk \'BEGIN {for (i=0;i<8192;i++) printf "%04x",i}\'';
  let page = yield ['shell_run', [command, 60000, 60000, false]];
  const id = page.activity;
  assert.match(id, /^activity_[0-9a-f]{32}$/);
  let cursor = 0;
  for (;;) {
    assert.equal(page.activity, id);
    assert(['running','completed'].includes(page.state), 'shell state ' + page.state);
    assert.equal(page.offset, cursor, 'output page offset');
    const part = Buffer.from(page.bytes ?? page.text);
    const next = cursor + part.length;
    assert.equal(page.next_offset, next, 'output page end');
    assert(next <= expected.length && part.equals(expected.subarray(cursor, next)), 'unexpected bytes at ' + cursor);
    if (page.state === 'completed') {
      assert.equal(page.exit_code, 0);
      assert.equal(page.total_bytes, expected.length, 'complete command output size');
      assert.equal(page.truncated, next < expected.length);
      if (next === expected.length) return '已读完 32768 字节';
      assert(next > cursor, 'completed output page made no progress');
    }
    cursor = next;
    page = yield ['shell_output', [id, cursor, true]];
  }
}

export async function runSequence(boot, {directory}) {
  await fixedBatch(boot, [{title:'逐页读取命令的全部输出', recipe:readOutput(), expected:'已读完 32768 字节'}], {
    files:await workerToolbox(directory),
    afterGateway(guest, [task]) {
      guest.observe('long output ' + JSON.stringify({bytes:32768, shell_calls:task.outcomes.length,
        tool_calls:task.calls.filter(call => call.tool).length, model_calls:task.calls.length}));
    },
  });
}
