import assert from 'node:assert/strict';
import test from 'node:test';
import {fixedDecision} from '../tests/guest-probes/workloads/terminal/serve.mjs';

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
