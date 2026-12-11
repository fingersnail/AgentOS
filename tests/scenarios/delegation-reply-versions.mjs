import assert from 'node:assert/strict';
import { chatBoot, respondWith } from '../correctness-chat.mjs';
import { objectId } from '../object-id.mjs';

export const network = true;
export const timeoutSeconds = 90;
export const paths = ['agents/install', 'components/webgw', 'components/stream', 'runtime/agent', 'tests/correctness-chat.mjs'];
const first = '同一委托的第一次统计', changed = '同一委托的修订统计', clicked = '单独回答用户点击';

function* openExit(state, index) {
  if (index === 0) {
    [state.env] = yield ['env.create', []];
    [state.display] = yield ['display.publish', [state.env, '统计', '<button>确认</button>']];
  }
  const entry = 'stage' + index, exit = 'missing' + index;
  const [hash] = yield ['stream.submit', [state.env, '.entry ' + entry + '\n.exit ' + exit + '\n' + entry + ':\nexit ' + exit + '\n']];
  const [flow] = yield ['stream.create', [hash, state.env]];
  state.flows[index] = flow;
  yield ['stream.start', [flow, state.env]];
  return first;
}

function worker(state) {
  let respond;
  return request => {
    const input = request.messages.filter(m => m.role === 'user').at(-1)?.content ?? '';
    if (!respond) {
      const turn = state.answers.length;
      if (turn === 0) {
        assert(input.includes('按类别'), 'worker needs the original delegation');
      } else if (turn <= 2) {
        assert(input.includes(state.flows[turn - 1]) && /开放|代码缺失|code[._ -]?miss/i.test(input),
          'expected a new code-missing wake for ' + state.flows[turn - 1] + ', observed ' + input);
      } else {
        assert.equal(turn, 3, 'unexpected worker wake after click');
        assert(input.includes('pick') && input.includes(state.display), 'worker did not receive the explicit display interaction');
      }
      if (turn >= 2) {
        const text = turn === 2 ? changed : clicked;
        state.answers.push(text);
        return {text};
      }
      respond = respondWith(openExit(state, turn), 'wake' + turn + '_');
    }
    const response = respond(request);
    if ('text' in response) {
      state.answers.push(response.text);
      respond = undefined;
    }
    return response;
  };
}

export function checkReplies(rows, original) {
  assert.deepEqual(rows.map(r => [r.message, r.text]), [[original, first], [original, changed], [original, clicked]],
    'expected one projection for identical answers, one changed answer, and one click answer');
  for (const {output} of rows) {
    assert.match(output.id, objectId);
    assert.match(output.version, /^(0|[1-9]\d*)$/);
  }
  const [a, b, c] = rows.map(r => r.output);
  assert.equal(a.id, b.id, 'changed answer must revise the original output');
  assert(BigInt(b.version) > BigInt(a.version), 'changed content must advance the version');
  assert.notEqual(c.id, a.id, 'explicit click must publish a separate output');
}

export async function runSequence(boot) {
  const state = {answers: [], flows: []};
  await chatBoot(boot, '按类别统计两次开放出口唤醒，并提供可以点击的展示。', worker(state),
    async ({receive, socket, message, guest}) => {
      const replies = [];
      let clickSent = false, clickAck = false;
      while (!clickAck || !replies.some(r => r.text === clicked)) {
        const row = await receive();
        if (row.type === 'result' && row.request === 2) {
          assert.deepEqual(row.values, []);
          clickAck = true;
        }
        if (row.type !== 'projection' || row.kind !== 'reply' || row.message !== message) continue;
        replies.push(row);
        if (row.text === changed && !clickSent) {
          assert.deepEqual(state.answers, [first, first, changed]);
          assert.equal(row.displays.length, 1);
          const display = row.displays[0].revision;
          assert.equal(display.id, state.display);
          socket.send(JSON.stringify({request: 2, command: {type: 'interact', display, operation: 'pick', content: {item: 1}}}));
          clickSent = true;
        }
      }
      assert.deepEqual(state.answers, [first, first, changed, clicked]);
      checkReplies(replies, message);
      guest.observe('worker_answers=4 projected_replies=3 versions=' + replies.map(r => r.output.version).join(','));
    });
}
