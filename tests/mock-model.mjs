import assert from 'node:assert/strict';
import { appendFileSync, readFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { setTimeout as sleep } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';

function parts(value, field) {
  const chunks = typeof value === 'string' ? [value] : value;
  assert(Array.isArray(chunks) && chunks.length > 0 && chunks.every(s => typeof s === 'string'),
    `${field} must be a string or a nonempty array of strings`);
  return chunks;
}

function count(value, field) {
  assert(Number.isSafeInteger(value) && value >= 0, `${field} must be a nonnegative integer`);
  return value;
}

function prepareStep(step) {
  assert(step && typeof step === 'object' && !Array.isArray(step), 'expected an object');
  if (Object.hasOwn(step, 'retry_after')) {
    assert.equal(Object.keys(step).length, 1, 'retry_after is a complete step');
    return { retryAfter: count(step.retry_after, 'retry_after') };
  }
  assert(Object.hasOwn(step, 'text') !== Object.hasOwn(step, 'tool_calls'), 'set either text or tool_calls');
  const message = { role: 'assistant', content: null };
  const deltas = [];
  let finishReason = 'stop';
  if (Object.hasOwn(step, 'text')) {
    const chunks = parts(step.text, 'text');
    message.content = chunks.join('');
    for (const content of chunks) deltas.push({ content });
  } else {
    assert(Array.isArray(step.tool_calls) && step.tool_calls.length > 0, 'expected one or more tool_calls');
    finishReason = 'tool_calls';
    message.tool_calls = step.tool_calls.map(({ id, name, arguments: args }, index) => {
      assert(typeof id === 'string' && id && typeof name === 'string' && name, 'tool call needs id and name');
      const chunks = parts(args, 'arguments');
      deltas.push({ tool_calls: [{ index, id, type: 'function', function: { name, arguments: chunks[0] } }] });
      for (const fragment of chunks.slice(1)) {
        deltas.push({ tool_calls: [{ index, function: { arguments: fragment } }] });
      }
      return { id, type: 'function', function: { name, arguments: chunks.join('') } };
    });
  }
  const usage = step.usage ?? { prompt_tokens: 0, completion_tokens: 0 };
  const prompt = count(usage.prompt_tokens, 'usage.prompt_tokens');
  const completion = count(usage.completion_tokens, 'usage.completion_tokens');
  const delayMs = count(step.delay_ms ?? 0, 'delay_ms');
  const firstTokenMs = count(step.first_token_ms ?? delayMs, 'first_token_ms');
  const tokenIntervalMs = count(step.token_interval_ms ?? delayMs, 'token_interval_ms');
  const disconnectAfter = step.disconnect_after;
  if (disconnectAfter !== undefined) {
    assert(Number.isSafeInteger(disconnectAfter) && disconnectAfter >= 1 && disconnectAfter <= deltas.length,
      'disconnect_after must identify a text or tool delta in this step');
  }
  return { message, deltas, finishReason, firstTokenMs, tokenIntervalMs, disconnectAfter,
    usage: { prompt_tokens: prompt, completion_tokens: completion, total_tokens: prompt + completion } };
}

function sendJson(res, status, body, headers = {}) {
  const bytes = Buffer.from(JSON.stringify(body));
  res.writeHead(status, { 'Content-Type': 'application/json', 'Content-Length': bytes.length, ...headers });
  res.end(bytes);
}

function sendError(res, status, message, type = 'invalid_request_error', headers = {}) {
  sendJson(res, status, { error: { message, type, code: type, param: null } }, headers);
}

async function sendStream(res, base, step, includeUsage) {
  res.writeHead(200, { 'Content-Type': 'text/event-stream', 'Cache-Control': 'no-cache' });
  const closed = new AbortController();
  res.once('close', () => closed.abort());
  function chunk(choices, usage = null) {
    const body = { ...base, object: 'chat.completion.chunk', choices };
    if (includeUsage) body.usage = usage;
    return `data: ${JSON.stringify(body)}\n\n`;
  }
  function choice(delta, finish_reason = null) {
    return [{ index: 0, delta, finish_reason }];
  }
  res.write(chunk(choice({ role: 'assistant', content: '' })));
  for (const [index, delta] of step.deltas.entries()) {
    const delay = index === 0 ? step.firstTokenMs : step.tokenIntervalMs;
    if (delay) await sleep(delay, undefined, { signal: closed.signal });
    if (res.destroyed) return;
    // Wait for the partial event to reach the socket before simulating a broken stream.
    await new Promise((resolve, reject) => res.write(chunk(choice(delta)), err => err ? reject(err) : resolve()));
    if (index + 1 === step.disconnectAfter) {
      res.destroy();
      return;
    }
  }
  res.write(chunk(choice({}, step.finishReason)));
  if (includeUsage) res.write(chunk([], step.usage));
  res.end('data: [DONE]\n\n');
}

export function createMockModel(script, { record, onScriptError, beforeReply } = {}) {
  assert(typeof script === 'function' || (Array.isArray(script) && script.length > 0),
    'script must be a nonempty array or a per-request function');
  const steps = typeof script === 'function' ? undefined : script.map((step, index) => {
    try { return prepareStep(step); }
    catch (error) { throw new Error(`script step ${index + 1}: ${error.message}`); }
  });
  if (record) appendFileSync(record, '');
  const requests = [];
  const server = createServer({ noDelay: true }, async (req, res) => {
    if (req.method !== 'POST' || req.url !== '/v1/chat/completions') {
      return sendError(res, 404, 'expected POST /v1/chat/completions');
    }
    let body, raw;
    try {
      const bytes = [];
      for await (const part of req) bytes.push(part);
      raw = Buffer.concat(bytes);
      body = JSON.parse(raw.toString('utf8'));
      assert(typeof body?.model === 'string' && body.model && Array.isArray(body.messages),
        'model and messages are required');
      assert(body.stream === undefined || typeof body.stream === 'boolean', 'stream must be a boolean');
    } catch (error) {
      if (!res.destroyed) sendError(res, 400, error.message);
      return;
    }
    try {
      // Reserve the step before the first await so a slow stream cannot consume a retry's reply.
      if (record) appendFileSync(record, JSON.stringify(body) + '\n');
      const index = requests.push(body) - 1;
      let step = steps?.[index];
      if (!steps) {
        try { step = prepareStep(script(body, raw)); }
        catch (error) {
          onScriptError?.(new Error(`model request ${index + 1}: ${error.message}`));
          return sendError(res, 409, 'request did not match the scripted conversation');
        }
      }
      if (!step) return sendError(res, 409, `mock script exhausted at request ${index + 1}`);
      if (beforeReply) await beforeReply(body);
      if (step.retryAfter !== undefined) {
        return sendError(res, 429, 'scripted rate limit', 'rate_limit_exceeded', { 'Retry-After': step.retryAfter });
      }
      const base = { id: `chatcmpl-mock-${index + 1}`, created: 0, model: body.model };
      if (body.stream) {
        await sendStream(res, base, step, body.stream_options?.include_usage === true);
      } else if (step.firstTokenMs || step.tokenIntervalMs || step.disconnectAfter !== undefined) {
        sendError(res, 409, `mock step ${index + 1} needs stream: true`);
      } else {
        sendJson(res, 200, { ...base, object: 'chat.completion', usage: step.usage,
          choices: [{ index: 0, message: step.message, finish_reason: step.finishReason }] });
      }
    } catch (error) {
      if (res.destroyed) return;
      if (res.headersSent) res.destroy();
      else sendError(res, 500, error.message, 'server_error');
    }
  });
  return { server, requests };
}

async function loadScript(path) {
  if (path.endsWith('.mjs')) {
    const module = await import(pathToFileURL(path));
    return module.default();
  }
  return JSON.parse(readFileSync(path, 'utf8'));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    const { values, positionals } = parseArgs({ allowPositionals: true, options: {
      port: { type: 'string', default: '18081' }, record: { type: 'string' },
    } });
    assert.equal(positionals.length, 1, 'usage: node tests/mock-model.mjs SCRIPT.json|SCRIPT.mjs [--port N] [--record FILE.jsonl]');
    const port = Number(values.port);
    assert(Number.isInteger(port) && port >= 0 && port <= 65535, 'port must be 0..65535');
    const script = await loadScript(positionals[0]);
    const { server } = createMockModel(script, { record: values.record, onScriptError: error => console.error(error.message) });
    server.on('error', error => { console.error(error.message); process.exitCode = 1; });
    server.listen(port, '127.0.0.1', () => {
      console.log(`mock model listening at http://127.0.0.1:${server.address().port}/v1/chat/completions`);
    });
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
