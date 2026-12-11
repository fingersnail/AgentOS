import assert from 'node:assert/strict';
import { workerToolbox } from '../host/agents/worker-toolbox.mjs';
import { fixedBatch } from '../fixed-chat.mjs';

export { paths } from '../tool-roundtrips.mjs';
export const network = true, programFiles = true;
export const memoryMiB = 512, diskMiB = 128, timeoutSeconds = 180;

function* readVersions() {
  const path = '/paged.txt';
  const original = '0123456789abcdef'.repeat(258);
  const write = yield ['file_write', [path, original]];
  assert.equal(write.exit_code, 0);
  assert.equal(write.activity, null);
  const first = yield ['file_read', [path]];
  assert.equal(first.truncated, true);
  assert.equal(first.text, original.slice(0, first.next_offset));
  assert.equal(first.total_bytes, original.length);
  const second = yield ['file_read', [path]];
  assert.notEqual(second.activity, first.activity);

  const overwrite = yield ['file_write', [path, 'new']];
  assert.equal(overwrite.exit_code, 0);
  const current = yield ['file_read', [path]];
  assert.equal(current.text, 'new');
  assert.equal(current.total_bytes, 3);
  assert.notEqual(current.version, first.version);
  const last = yield ['shell_output', [first.activity, first.next_offset, true]];
  assert.equal(last.output, first.output);
  assert.equal(last.version, first.version);
  assert.equal(last.text, original.slice(first.next_offset));
  assert.equal(last.truncated, false);

  const missing = yield ['file_read', ['/alias.txt']];
  assert.equal(missing.state, 'missing');
  const bound = yield ['file_bind', [missing.missing, path, 0]];
  assert.equal(bound.state, 'bound');
  const alias = yield ['shell_output', [missing.activity, 0, true]];
  assert.equal(alias.text, 'new');
  assert.equal(alias.output, current.output);
  assert.equal(alias.version, current.version);

  const chmod = yield ['shell_run', ['/bin/busybox chmod 000 /paged.txt', 30000, 60000, false]];
  assert.equal(chmod.exit_code, 0);
  const denied = yield ['file_read', [path]];
  assert.equal(denied.exit_code, 1);
  assert.match(denied.text, /Permission denied/);
  yield ['shell_output', [second.activity, second.next_offset, true], 'tool error: InvalidArguments'];
  return '文件版本与权限已核对';
}

export async function runSequence(boot, {directory}) {
  await fixedBatch(boot, [{
    title: '写入后读取旧的第二页，绑定缺失路径并撤销读权限',
    recipe: readVersions(),
    expected: '文件版本与权限已核对',
  }], {files: await workerToolbox(directory)});
}
