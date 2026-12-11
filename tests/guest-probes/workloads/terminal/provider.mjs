import assert from 'node:assert/strict';
import {appendFileSync} from 'node:fs';
import {toolResult} from '../../../../tests/model-turn.mjs';
import session from '../session/provider.mjs';
import logSummary from './log-summary.mjs';
import regexLog from './regex-log.mjs';
import cancel from './cancel-async-tasks.mjs';
import pipeline from './processing-pipeline.mjs';
import {qualityNames, qualityTask} from './quality.mjs';

const tasks = {'log-summary': logSummary, 'regex-log': regexLog, 'cancel-async-tasks': cancel, 'processing-pipeline': pipeline};

export function hasCompactPlan(name, tools) {
  if (name === 'log-summary' && tools.some(t => t.function.name === 'work.run_file')) return true;
  return Object.hasOwn(tasks, name) && ['work.compute', 'work.buffer', 'shell_run']
    .every(name => tools.some(tool => tool.function.name === name));
}

export function* runTask(name, input, env, compact = false, fileInterface = false) {
  if (name === 'integer-session') return yield* session(input, env);
  const task = tasks[name];
  assert(task || qualityNames.includes(name), "unknown terminal task");
  if (!compact) {
    const [files] = yield ['linux.mount_tools', [env]];
    assert(files > 0);
  }
  if (!task) return yield* qualityTask(name, input, env);
  return yield* task(input, env, compact, fileInterface);
}

export default function provider() {
  const task = process.env.TERMINAL_TASK;
  assert(tasks[task], 'unknown terminal task');
  let steps, lastCall, sequence = 0, reply;
  const trace = value => appendFileSync(process.env.TERMINAL_TRACE, JSON.stringify(value) + '\n');
  return req => {
    const byRole = role => req.messages.filter(m => m.role === role).map(m => m.content).join('\n');
    const sys = byRole('system'), input = byRole('user');
    if (sys.includes('你是管家') || sys.includes('你是路由')) {
      const roster = input.match(/分工与积压\n([^\n]+)/);
      const choice = roster && JSON.parse(roster[1])[0]?.number;
      assert(Number.isSafeInteger(choice), 'no candidate worker');
      const selection = sys.includes('你是管家') ? {candidates: [choice]} : {choice};
      const delivery = task === 'log-summary' ? {environment:'compute', outputs:['/app/summary.csv']} : {environment:'program'};
      return {text: JSON.stringify({...selection, ...delivery, reason: '命令行任务'})};
    }
    if (reply !== undefined) return {text: reply};
    try {
      steps ??= runTask(task, input, sys.match(/environment_[a-f0-9]{32}/)[0]);
      let result;
      if (lastCall) {
        const raw = toolResult(req, lastCall);
        trace({call: lastCall.name, result: raw});
        assert(!raw.startsWith('tool error:'), lastCall.name + ' returned ' + raw);
        result = JSON.parse(raw);
      }
      const {done, value} = steps.next(result);
      if (done) {
        assert.equal(typeof value, 'string');
        reply = value;
        return {text: reply};
      }
      const [name, values] = value;
      const sig = req.tools.find(t => t.function.name === name)?.function;
      assert(sig, 'worker lacks tool ' + name);
      const keys = sig.parameters.required ?? [];
      assert.equal(keys.length, values.length, name + ' parameters');
      lastCall = {id: 'terminal_' + ++sequence, name,
        arguments: JSON.stringify(Object.fromEntries(keys.map((k, i) => [k, values[i]])))};
      return {tool_calls: [lastCall]};
    } catch (error) {
      trace({error: String(error), tool: lastCall?.name});
      reply = 'Fixture failed: ' + error.message;
      return {text: reply};
    }
  };
}
