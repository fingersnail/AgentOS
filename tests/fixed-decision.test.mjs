import assert from 'node:assert/strict';
import test from 'node:test';
import {fixedDecision} from '../tests/guest-probes/workloads/terminal/serve.mjs';
import {fileDecision} from './q1/file-decision.mjs';

test('file replay identifies the worker and delivery feedback in both assignment formats', () => {
  const input = 'web-input_' + 'a'.repeat(32);
  const message = 'message_' + 'b'.repeat(32);
  const inputs = {log:'attachment_0'};
  const plans = {'log-summary': {version:'file-interface-v2', inputs, guest:[[]], rounds:[[{tool:'complete'}]],
    sha256:'1'.repeat(64), round_sha256:['2'.repeat(64)], logical_bytes:[12]}};
  for (const [header, attachments, rejection] of [
    [`委托输入 ${input}，原消息 ${message}。`, '附件的可写区域（与文件共享字节）：', '请先在委托环境中交付声明的文件 /report。'],
    [`Delegate input ${input}, original message ${message}.`, 'Writable area of the attachment (with file shared bytes): ',
      'Please deliver the declared file /report first in the entrusted environment.'],
  ]) {
    const messages = [{role:'user', content:[header, '任务 2（log-summary）', attachments+JSON.stringify(inputs)].join('\n')}];
    const decide = () => fileDecision(plans, JSON.stringify({stream:true, tools:[], messages}), 'fixture', 0);
    const result = decide().observation;
    assert.deepEqual([result.input, result.message, result.index, result.tool], [input, message, 2, null]);
    messages.push({role:'user', content:rejection});
    assert.throws(decide, error => error.fixedDivergence?.delivery_reason === 'missing_ordinary_path');
  }
});

test('a repeated tool schema still validates this request and its actual tool list', () => {
  const id = 'a'.repeat(32);
  const content = `委托输入 web-input_${id}，原消息 message_${id}。\n任务 1（log-summary）\n工作环境 environment_${id}`;
  const messages = [{role: 'user', content}];
  const tools = [{function: {name: 'linux.mount_tools', parameters: {required: ['env']}}}];
  const wire = JSON.stringify({messages, tools, stream: true});
  const decision = raw => fixedDecision(Buffer.from(raw), 'terminal-fixed', 0);
  const first = decision(wire);
  const other = decision(wire.replaceAll(id, 'b'.repeat(32)));
  assert.notEqual(first.observation.message, other.observation.message);
  assert.notDeepEqual(first.parts(), other.parts());
  assert.throws(() => decision(JSON.stringify({messages, nested: {messages, tools}, tools: [], stream: true})),
    /worker lacks tool/);
  assert.throws(() => decision(wire.replace('"stream":true', '"tools":[],"stream":true')), /worker lacks tool/);
  assert.throws(() => decision(wire.replace('"stream":true', '')), SyntaxError);
  assert.deepEqual(decision(wire).parts(), first.parts());
});

test('a rejected appended tool result leaves the original delegation replayable', async () => {
  const {normalizedId} = await import('./q1/fixed-id.mjs');
  const id = 'a'.repeat(32);
  const content = `委托输入 web-input_${id}，原消息 message_${id}。\n任务 1（log-summary）\n输入文件的名称与全文如下。\n{"a.log":"INFO ok"}\n工作环境 environment_${id}`;
  const tool = (name, required) => ({function: {name, parameters: {required}}});
  const body = {messages: [{role:'user', content}],
    tools: [tool('linux.mount_tools', ['env']), tool('env.declare', ['env','name','kind','path'])], stream:true};
  const history = {};
  function turn(state) {
    const wire = Buffer.from(JSON.stringify(body));
    const result = fixedDecision(wire, 'terminal-fixed', 0, state);
    const responseId = normalizedId(wire, result, state);
    assert.ok(responseId);
    return result.parts().join(responseId);
  }
  const first = turn(history);
  const call = JSON.parse(first.split('\n\n')[1].slice(6)).choices[0].delta.tool_calls[0];
  body.messages.push({role:'assistant', tool_calls:[call]}, {role:'tool', tool_call_id:call.id, content:'invalid JSON'});
  assert.throws(() => turn(history), SyntaxError);
  body.messages.at(-1).content = '[8]';
  assert.equal(turn(history), turn({}));
  body.messages[0].content = content.replace('任务 1', '任务 2');
  assert.equal(turn(history), turn({}));
});
