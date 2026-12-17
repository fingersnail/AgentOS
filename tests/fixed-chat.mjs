import assert from 'node:assert/strict';
import { withGuestModel } from './guest-model.mjs';
import { respondWith } from './correctness-chat.mjs';
import { fixedAssignment } from './model-scripts/assignment.mjs';
import { gateway } from './q1/guest.mjs';

// Submit all prompts before reading replies. Identify each model request from its
// delegation, including separate workers that use the same private filename.
export async function fixedBatch(boot, cases, {phase = 'm4-demo', route = (request, role, task) => ({text:JSON.stringify(fixedAssignment(request, role, task))}), afterGateway, withSession, beforeReply, ...options} = {}) {
  const tasks = cases.map((c, id) => {
    const state = { id, prompt: '按类别执行验收 ' + id + '。' + c.title, attachments: c.attachments,
      environment:c.environment ?? 'program', outputs:c.outputs,
      calls: [], outcomes: [], reply: null, expected: c.expected, error: null };
    state.respond = respondWith(c.recipe, 'task_' + id + '_', (tool, result) => {
      if (result?.state) state.outcomes.push({tool, state:result.state, activity:result.activity,
        missing:result.missing, exit_code:result.exit_code, text:result.text});
    });
    return state;
  });
  const provider = request => {
    const system = request.messages.find(m => m.role === 'system')?.content || '';
    const role = /你是管家|You are the steward/.test(system) ? 'steward' :
      /你是路由|You are the router/.test(system) ? 'router' : 'worker';
    const marker = role === 'worker' ? /^(?:委托输入|Delegate input) web-input_[a-f0-9]{32}/ :
      /^(?:用户原消息 |User message )?message_[a-f0-9]{32}$/m;
    const input = request.messages.findLast(m => m.role === 'user' && marker.test(m.content));
    const body = input?.content;
    const subject = body?.slice(body.search(marker)).split('\n').find(line => line.startsWith('按类别执行验收 '));
    const task = tasks.find(t => t.prompt === subject);
    assert(task, 'model request is missing its submitted task ID');
    const call = {role};
    task.calls.push(call);
    try {
      if (task.error) return {text:'检查失败：' + task.error};
      const answer = role === 'worker' ? task.respond(request) : route(request, role, task);
      call.tool = answer.tool_calls?.[0]?.name ?? null;
      return answer;
    } catch (error) {
      task.error ??= error.message;
      return {text:'检查失败：' + task.error};
    }
  };
  return withGuestModel(provider, () => boot(phase, async guest => {
    await guest.expectLine('webgw: ready');
    const socket = await guest.websocket('/ws/v1');
    try {
      const submit = () => gateway(socket, tasks, async partial => {
        for (const r of partial) Object.assign(tasks[r.id], {message:r.message, reply:r.reply});
      });
      const rows = withSession ? await withSession(guest, tasks, submit) : await submit();
      for (const row of rows) {
        const task = tasks[row.id];
        assert.equal(task.error, null, task.error);
        assert.equal(row.reply, task.expected, task.prompt);
      }
    } finally {
      socket.close();
      for (const {id, message, reply, expected, calls, error, outcomes} of tasks)
        guest.observe('answer ' + JSON.stringify({id,message,reply,expected,model_calls:calls.length,calls,error,outcomes}));
    }
    await guest.sendLine('quit');
    await guest.expectLine('m4-demo: ok');
    if (afterGateway) await afterGateway(guest, tasks);
  }, options), {beforeReply});
}
