import assert from 'node:assert/strict';
import { randomInt } from 'node:crypto';
import { firefox, gatewayReplies } from '../fixtures/firefox.mjs';
import { withGuestModel } from '../guest-model.mjs';
import { workerToolbox } from '../host/agents/worker-toolbox.mjs';
import { toolResult } from '../model-turn.mjs';

// Use the installed kernel and its public model configuration. The browser,
// provider and Linux executable are all external to the kernel image.
export const explicitOnly = true, guestProbes = false, network = true, programFiles = true;
export const diskMiB = 128, memoryMiB = 512, timeoutSeconds = 120;
export const paths = ['components/webgw', 'components/model', 'components/linux', 'runtime/harness',
  'agents/conversation', 'agents/install', 'tests/fixtures/demo-browser.py', 'tests/fixtures/firefox.mjs',
  'tests/guest-model.mjs', 'tests/host/agents/worker-toolbox.mjs', 'tests/mock-model.mjs', 'tests/model-turn.mjs'];

export async function runSequence(boot, { directory, signal }) {
  const left = randomInt(10, 100), right = randomInt(100, 1000);
  const path = `/missing-${left}-${right}`;
  const turns = [
    { id: 'calculate', prompt: `请用 shell 计算 ${left} + ${right}，只回复结果。`,
      command: `echo $((${left} + ${right}))`, exit: 0, reply: String(left + right) },
    { id: 'read_missing', prompt: `请用 shell 读取 ${path}，如果失败请原样回复错误信息。`,
      command: `/bin/busybox cat ${path}`, exit: 1, reply: `cat: can't open '${path}': No such file or directory` },
  ];
  const results = new Map();
  function provider(request) {
    assert.equal(request.model, 'mock');
    const inputs = request.messages.filter(m => m.role === 'user').map(m => m.content);
    const input = inputs.findLast(text => turns.some(turn => text.includes(turn.prompt)));
    const turn = turns.findLast(turn => input?.includes(turn.prompt));
    assert(turn, 'original browser prompt missing from model input');
    const system = request.messages.find(m => m.role === 'system').content;
    if (/你是管家|你是路由/.test(system)) {
      const roster = inputs.join('\n').match(/分工与积压\n([^\n]+)/);
      const choice = roster && JSON.parse(roster[1])[0]?.number;
      assert(Number.isSafeInteger(choice), 'missing numbered worker');
      const decision = system.includes('你是管家') ? { candidates: [choice] } : { choice };
      return { text: JSON.stringify({ ...decision, environment: 'program', outputs: [] }) };
    }
    const call = { id: turn.id, name: 'shell_run', arguments: JSON.stringify({
      command: turn.command, wait_ms: 20000, lifetime_ms: 60000, closed_paths: true,
    }) };
    if (!request.messages.some(m => m.role === 'tool' && m.tool_call_id === call.id)) {
      assert(request.tools.some(t => t.function.name === call.name));
      return { tool_calls: [call] };
    }
    const result = JSON.parse(toolResult(request, call));
    assert.equal(result.state, 'completed');
    assert.equal(result.exit_code, turn.exit);
    assert.equal(result.text, turn.reply + '\n');
    results.set(turn.id, result);
    return { text: result.text.trimEnd() };
  }

  await firefox(['--available'], signal);
  const files = await workerToolbox(directory);
  await withGuestModel(provider, () => boot('web-gateway', async guest => {
    const exchanges = turns.map(({ prompt, reply }) => ({ prompt, reply }));
    const { firefox: version, rows } = await gatewayReplies(guest, exchanges, signal);
    for (const [index, turn] of turns.entries()) {
      const row = rows[index], result = results.get(turn.id);
      assert.equal(row.reply, result.text.trimEnd());
      guest.observe(`Firefox ${version} message=${row.message} shell_run ${turn.command} exit=${result.exit_code} reply=${row.reply}`);
    }
    await guest.sendLine('quit');
  }, { files }));
}
