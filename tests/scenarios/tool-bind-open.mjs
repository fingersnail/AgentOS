import assert from 'node:assert/strict';
import {workerToolbox} from '../host/agents/worker-toolbox.mjs';
import {fixedBatch} from '../fixed-chat.mjs';

export {paths} from '../tool-roundtrips.mjs';
export const network = true, programFiles = true;
export const memoryMiB = 512, diskMiB = 128, timeoutSeconds = 180;

function* bindOpen(environment) {
  const src = '/bind-source';
  const waiting = '/bind-waiting';
  const denied = '/bind-denied';
  const explicit = '/bind-explicit';
  const bytes = 'binding complete\n';
  assert.equal((yield ['file_write', [src, bytes]]).exit_code, 0);

  const missing = yield ['shell_run', ['/bin/busybox cat ' + waiting, 30000, 60000, false]];
  const job = missing.state === 'running'
    ? yield ['shell_output', [missing.activity, 0, true]] : missing;
  assert.equal(job.state, 'missing');
  assert.equal(job.missing, waiting);
  const list = () => ['shell_run', ['/bin/busybox ls -1 /', 30000, 60000, true]];
  const names = result => {
    assert.equal(result.exit_code, 0);
    return result.text.trimEnd().split('\n');
  };
  assert(!names(yield list()).includes(waiting.slice(1)));
  assert.equal((yield ['file_bind', [waiting, src, 0]]).state, 'bound');
  const resumed = yield ['shell_output', [job.activity, 0, true]];
  assert.equal(resumed.activity, job.activity);
  assert.equal(resumed.text, bytes);
  assert(names(yield list()).includes(waiting.slice(1)));

  const attempt = yield ['shell_run', ['/bin/busybox cat ' + denied, 30000, 60000, false]];
  const pending = attempt.state === 'running'
    ? yield ['shell_output', [attempt.activity, 0, true]] : attempt;
  assert.equal(pending.state, 'missing');
  assert.equal(pending.missing, denied);
  yield ['linux.deny_path', [pending.activity]];
  const failed = yield ['shell_output', [pending.activity, 0, true]];
  assert.equal(failed.exit_code, 1);
  assert(!names(yield list()).includes(denied.slice(1)));
  assert.equal((yield ['file_bind', [denied, src, 0]]).state, 'bound');
  assert.equal((yield ['file_read', [denied]]).text, bytes);

  const env = environment();
  assert.match(env, /^environment_[0-9a-f]{32}$/);
  yield ['env.declare', [env, 'declared_file', 'region', explicit]];
  assert.equal((yield ['file_bind', [explicit, src, 0]]).state, 'bound');
  assert.equal((yield ['file_read', [explicit]]).text, bytes);

  const message = 'no waiting file slot at this path; open the absolute path and use the missing path from that operation';
  const closed = '/closed-without-slot';
  assert.equal((yield ['shell_run', ['/bin/busybox cat ' + closed, 30000, 60000, true]]).exit_code, 1);
  yield ['file_bind', [closed, src, 0], 'tool error: Failed(' + JSON.stringify(JSON.stringify(message)) + ')'];
  yield ['file_bind', ['/never-opened', src, 0], 'tool error: Failed(' + JSON.stringify(JSON.stringify(message)) + ')'];
  assert(!names(yield list()).includes('never-opened'));
  return '开放槽补绑完成';
}

export async function runSequence(boot, {directory}) {
  let environment;
  await fixedBatch(boot, [{
    title: '补绑等待、已拒绝及显式声明的文件',
    recipe: bindOpen(() => environment),
    expected: '开放槽补绑完成',
  }], {
    files: await workerToolbox(directory),
    beforeReply(request) {
      for (const message of request.messages) {
        if (message.role === 'user') {
          const match = message.content.match(/工作环境 (environment_[0-9a-f]{32})/);
          if (match) environment = match[1];
        }
      }
    },
  });
}
