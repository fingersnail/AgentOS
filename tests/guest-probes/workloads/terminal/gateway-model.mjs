import assert from 'node:assert/strict';
import {hasCompactPlan, runTask} from './provider.mjs';

const assignment = /委托输入 (web-input_[a-f0-9]{32})，原消息 (message_[a-f0-9]{32})/;
const original = /用户原消息 (message_[a-f0-9]{32})/;
const subject = /任务 (\d+)（([a-z][a-z0-9-]+)）/;

function toolCall(tools, id, [name, values]) {
  const signature = tools.find(t => t.function.name === name)?.function;
  assert(signature, 'worker lacks tool ' + name);
  const keys = signature.parameters.required ?? [];
  assert.equal(keys.length, values.length, name + ' parameters');
  return {id, name, arguments: Object.fromEntries(keys.map((key, i) => [key, values[i]]))};
}

function delegation(messages) {
  const system = messages.filter(m => m.role === 'system').map(m => m.content).join('\n');
  const role = system.includes('你是管家') ? 'steward' : system.includes('你是路由') ? 'router' : 'worker';
  const marker = role === 'worker' ? assignment : original;
  const start = messages.findLastIndex(m => m.role === 'user' && marker.test(m.content) && subject.test(m.content));
  assert(start >= 0, 'request has no marked original task for ' + role);
  const input = messages[start].content;
  const message = input.match(marker).at(-1);
  const [, index, task] = input.match(subject);
  return {input, start, info: {role, message, task, index: Number(index)}};
}

// Replay only the current delegation's calls. The generator obtains every ID,
// file byte and process status from this request's paired tool results.
export function decide(request, history) {
  const {messages, tools = []} = request;
  // A byte-verified append reuses the already validated original task. A new
  // user or system message can change its meaning and requires a fresh lookup.
  const saved = history?.worker;
  if (history) history.worker = null;
  const resume = saved && saved.tools === tools && messages.length > saved.messages.length &&
    saved.messages.every((m, i) => messages[i] === m) &&
    messages.slice(saved.messages.length).every(m => m.role === 'assistant' || m.role === 'tool');
  const {input, start, info} = resume ? saved : delegation(messages);
  const {role, message, task} = info;
  if (role !== 'worker') {
    const roster = input.match(/分工与积压\n([^\n]+)\n管家候选/);
    assert(roster, 'missing worker list');
    const workers = JSON.parse(roster[1]);
    const responsibility = '承接命令行委托 ' + message;
    // Concurrent router snapshots can all show the same idle worker. The demo
    // keeps one conversation per worker. Only the original message ID is
    // unique across batches; a client can submit task index zero again.
    const candidate = workers.find(w => w.responsibility === responsibility);
    if (candidate) assert.match(candidate.recipient, /^agent_[a-f0-9]{32}$/);
    const reason = '执行用户给出的命令行任务';
    const decision = role === 'steward'
      ? {candidates: candidate ? [candidate.number] : []}
      : candidate ? {choice: candidate.number, reason} : {create: {responsibility}, reason};
    if (messages.some(m => m.role === 'system' && m.content.includes('work.run_file'))) {
      decision.environment = task === 'log-summary' ? 'compute' : 'program';
      if (decision.environment === 'compute') decision.outputs = ['/app/summary.csv'];
    }
    return {...info, text: JSON.stringify(decision)};
  }

  const environment = resume ? saved.environment : input.match(/工作环境 (environment_[a-f0-9]{32})/)?.[1];
  assert(environment, 'missing private work environment');
  const prefix = 'term_' + message.slice(8) + '_';
  const compact = resume ? saved.compact : hasCompactPlan(task, tools);
  const fileInterface = tools.some(t => t.function.name === 'work.run_file');
  const steps = resume ? saved.steps : runTask(task, input, environment, compact, fileInterface);
  let step = resume ? saved.step : steps.next(), sequence = resume ? saved.sequence : 1;
  let describeRetries = resume ? saved.describeRetries : 0;
  const callsForStep = () => (step.value.calls ?? [step.value]).map((spec, i) =>
    toolCall(tools, prefix + (sequence + i), spec));
  let pending = [], results = [];
  for (const m of messages.slice(resume ? saved.messages.length : start + 1)) {
    if (m.role === 'assistant') {
      const sent = (m.tool_calls ?? []).filter(call => call.id.startsWith(prefix));
      if (!sent.length) continue;
      assert(!pending.length && !step.done, 'unexpected historical call');
      pending = callsForStep();
      assert.equal(sent.length, pending.length, 'incomplete historical call group');
      for (const [i, call] of sent.entries()) {
        assert.equal(call.id, pending[i].id);
        assert.equal(call.function.name, pending[i].name);
        assert.deepEqual(JSON.parse(call.function.arguments), pending[i].arguments);
      }
    } else if (m.role === 'tool' && m.tool_call_id?.startsWith(prefix)) {
      const call = pending.shift();
      assert.equal(m.tool_call_id, call?.id, 'tool result without matching call');
      if (task === 'log-summary' && call.name === 'stream.describe'
          && m.content === 'tool error: Failed("Running")') {
        assert(describeRetries < 8, 'stream.describe stayed Running after 8 retries');
        describeRetries++;
      } else {
        const waiting = task === 'integer-session' && call.name === 'stream.frame.read'
          && ['tool error: Failed("Running")', 'tool error: Failed("UnknownObject")'].includes(m.content);
        assert(waiting || !m.content.startsWith('tool error:'), call.name + ': ' + m.content);
        results.push(waiting ? [null] : JSON.parse(m.content));
        if (!pending.length) {
          step = steps.next(step.value.calls ? results : results[0]);
          results = [];
        }
        describeRetries = 0;
      }
      sequence++;
    }
  }
  assert(!pending.length, 'tool result missing from request');
  const plan = compact ? {worker_plan: fileInterface ? 'file-interface-v1' : 'bound-tools-v1'} : {};
  if (step.done) {
    assert.equal(typeof step.value, 'string');
    return {...info, ...plan, environment, sequence, text: step.value};
  }
  const calls = callsForStep();
  const [call] = calls;
  const sessionStep = task === 'integer-session' && step.value[2] !== undefined
    ? {step: step.value[2], ...(call.name === 'stream.frame.read' ? {activity: step.value[1][0]} : {})} : {};
  const retry = describeRetries ? {describe_retry: describeRetries} : {};
  const describe = {};
  if (task === 'log-summary' && call.name === 'stream.describe') {
    describe.activity = call.arguments.activity;
    const position = step.value[2];
    if (!describeRetries && position !== undefined) {
      describe.describe_poll = {result_call_id: prefix + (sequence - 1), position};
    }
  }
  if (history) history.worker = {messages, tools, input, info, environment, start, steps, step, sequence, describeRetries, compact};
  return {...info, ...plan, environment, sequence, ...sessionStep, ...retry, ...describe,
    logicalCalls: (step.value.calls ?? [step.value]).map(([name, args]) => [name, args]),
    ...(calls.length === 1 ? {call} : {calls})};
}
