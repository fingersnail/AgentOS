import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import test from 'node:test';
import { createMockModel } from './mock-model.mjs';

const prefix = [{ role: 'system', content: '固定前缀' }];
const body = { model: 'mock', messages: [...prefix, { role: 'user', content: '求平均值' }] };
const example = JSON.parse(await readFile(new URL('./model-scripts/tool-round.json', import.meta.url), 'utf8'));

test('standalone mock loads the HTTPS scenario factory and serves its control and retry steps', { timeout: 5000 }, async t => {
  const child = spawn(process.execPath, ['mock-model.mjs', 'model-scripts/https-retry.mjs', '--port', '0'],
    { cwd: new URL('.', import.meta.url), stdio: ['ignore', 'pipe', 'inherit'] });
  const exited = once(child, 'close');
  t.after(async () => { child.kill(); await exited; });
  const lines = createInterface({ input: child.stdout });
  const { value } = await lines[Symbol.asyncIterator]().next();
  assert.match(value ?? '', /^mock model listening at http:\/\/127\.0\.0\.1:\d+\/v1\/chat\/completions$/);
  const url = value.split(' ').at(-1);
  const post = () => fetch(url, { method: 'POST', body: JSON.stringify(body) });
  assert.equal((await (await post()).json()).choices[0].message.content, '首个请求');
  assert.equal((await post()).status, 429);
});

async function serve(t, script, options) {
  const { server, requests } = createMockModel(script, options);
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  t.after(() => new Promise(resolve => {
    server.close(resolve);
    server.closeAllConnections();
  }));
  const url = `http://127.0.0.1:${server.address().port}/v1/chat/completions`;
  function post(request = body) {
    return fetch(url, { method: 'POST', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(request) });
  }
  return { url, post, requests };
}

async function readStream(response) {
  assert.equal(response.status, 200);
  assert.equal(response.headers.get('content-type'), 'text/event-stream');
  const events = (await response.text()).trimEnd().split('\n\n');
  assert.equal(events.pop(), 'data: [DONE]');
  return events.map(event => {
    assert(event.startsWith('data: '));
    return JSON.parse(event.slice(6));
  });
}

test('non-streaming tool round, text, usage and recorded request prefix', async t => {
  const dir = await mkdtemp(join(tmpdir(), 'agent-os-model-'));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const record = join(dir, 'requests.jsonl');
  const { post, requests } = await serve(t, example, { record });
  const first = await (await post()).json();
  assert.equal(first.object, 'chat.completion');
  assert.equal(first.model, body.model);
  const choice = first.choices[0];
  assert.equal(choice.finish_reason, 'tool_calls');
  assert.deepEqual(choice.message, { role: 'assistant', content: null, tool_calls: [{
    id: 'call_1', type: 'function', function: { name: 'summarize', arguments: '{"values":[2,4]}' },
  }] });
  const continuation = { ...body, messages: [...body.messages, choice.message,
    { role: 'tool', tool_call_id: 'call_1', content: '3' }] };
  const second = await (await post(continuation)).json();
  assert.equal(second.choices[0].message.content, '平均值为 3。');
  assert.equal(second.choices[0].finish_reason, 'stop');
  assert.deepEqual(second.usage, { prompt_tokens: 20, completion_tokens: 4, total_tokens: 24 });
  assert.deepEqual(requests, [body, continuation]);
  const logged = (await readFile(record, 'utf8')).trimEnd().split('\n').map(line => JSON.parse(line));
  assert.deepEqual(logged, requests);
  for (const request of logged) assert.deepEqual(request.messages.slice(0, prefix.length), prefix);
});

test('SSE preserves tool indices, arguments, IDs and final usage chunk', async t => {
  const calls = [...example[0].tool_calls, { id: 'call_2', name: 'finish', arguments: '{}' }];
  const { post } = await serve(t, [{ ...example[0], tool_calls: calls }, example[1]]);
  const chunks = await readStream(await post({ ...body, stream: true, stream_options: { include_usage: true } }));
  assert(chunks.every(c => c.id === chunks[0].id && c.model === 'mock' && c.object === 'chat.completion.chunk'));
  const usage = chunks.pop();
  assert.deepEqual(usage.choices, []);
  assert.deepEqual(usage.usage, { prompt_tokens: 12, completion_tokens: 5, total_tokens: 17 });
  assert(chunks.every(c => c.usage === null));
  const choices = chunks.map(c => c.choices[0]);
  assert.equal(choices.shift().delta.role, 'assistant');
  assert.equal(choices.pop().finish_reason, 'tool_calls');
  assert.deepEqual(choices.flatMap(c => c.delta.tool_calls), [
    { index: 0, id: 'call_1', type: 'function', function: { name: 'summarize', arguments: '{"values":' } },
    { index: 0, function: { arguments: '[2,4]}' } },
    { index: 1, id: 'call_2', type: 'function', function: { name: 'finish', arguments: '{}' } },
  ]);
  const plain = await readStream(await post({ ...body, stream: true }));
  assert(plain.every(c => !Object.hasOwn(c, 'usage')));
  assert.equal(plain.at(-1).choices[0].finish_reason, 'stop');
  assert.deepEqual(plain.slice(1, -1).map(c => c.choices[0].delta.content), example[1].text);
});

test('429, incomplete SSE and successful retry consume exactly three steps', async t => {
  const { post, requests } = await serve(t, [
    { retry_after: 2 }, { text: ['partial', 'discarded'], delay_ms: 15, disconnect_after: 1 }, { text: 'recovered' },
  ]);
  const attempt = { ...body, stream: true };
  const limited = await post(attempt);
  assert.equal(limited.status, 429);
  assert.equal(limited.headers.get('retry-after'), '2');
  assert.equal((await limited.json()).error.code, 'rate_limit_exceeded');
  const partial = await post(attempt);
  assert.equal(partial.status, 200);
  const bytes = [];
  await assert.rejects(async () => {
    for await (const part of partial.body) bytes.push(part);
  });
  const wire = Buffer.concat(bytes).toString('utf8');
  assert.match(wire, /"content":"partial"/);
  assert.doesNotMatch(wire, /discarded|\[DONE\]/);
  const final = await readStream(await post(attempt));
  assert.equal(final[1].choices[0].delta.content, 'recovered');
  assert.deepEqual(requests, [attempt, attempt, attempt]);
  assert.equal((await post()).status, 409);
});

test('a slow stream reserves its step before a concurrent request', async t => {
  const { post } = await serve(t, [{ text: ['a', 'b'], delay_ms: 30 }, { text: 'second' }]);
  const start = performance.now();
  const first = await post({ ...body, stream: true });
  const second = await (await post()).json();
  assert.equal(second.choices[0].message.content, 'second');
  assert.deepEqual((await readStream(first)).slice(1, -1).map(c => c.choices[0].delta.content), ['a', 'b']);
  assert(performance.now() - start >= 55, 'both scripted delays must elapse');
});

test('first content token latency and subsequent token intervals can be configured independently', async t => {
  const { post } = await serve(t, [
    { text: ['a', 'b', 'c'], first_token_ms: 45, token_interval_ms: 0 },
    { text: ['d', 'e', 'f'], first_token_ms: 0, token_interval_ms: 20 },
  ]);
  for (const minimum of [40, 35]) {
    const start = performance.now();
    const response = await post({ ...body, stream: true });
    assert.equal(response.status, 200);
    assert.match(await response.text(), /\[DONE\]/);
    assert(performance.now() - start >= minimum, 'configured content token delays must elapse');
  }
});

test('invalid requests leave the next step available, invalid scripts fail before listen', async t => {
  assert.throws(() => createMockModel([{ text: 'one', disconnect_after: 2 }]), /step 1.*disconnect_after/);
  const { url, post, requests } = await serve(t, [{ text: 'one' }]);
  assert.equal((await fetch(url)).status, 404);
  assert.equal((await fetch(url, { method: 'POST', body: '{' })).status, 400);
  assert.equal((await post({ messages: [] })).status, 400);
  assert.equal(requests.length, 0);
  assert.equal((await (await post()).json()).choices[0].message.content, 'one');
});
