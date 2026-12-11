import assert from 'node:assert/strict';
import { appendFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { join } from 'node:path';

// This provider assigns seven tokens to the first two messages. A different
// cache route or ordering is cold even when both messages have been seen.
const prefixes = new Set();
const raw = join(process.argv[2], 'raw.jsonl');
const server = createServer(async (req, res) => {
  assert.equal(req.url, '/v1/chat/completions');
  const chunks = [];
  for await (const chunk of req) chunks.push(chunk);
  const bytes = Buffer.concat(chunks);
  appendFileSync(raw, Buffer.concat([bytes, Buffer.from('\n')]));
  const body = JSON.parse(bytes);
  assert.equal(body.stream, true);
  assert.equal(body.stream_options.include_usage, true);
  assert.match(body.prompt_cache_key, /^[0-9a-f]{64}$/);
  // The first reader-specific message follows two shared blocks. Compare the
  // actual UTF-8 bytes, including the model, role tags and escaped content.
  const suffix = bytes.indexOf('reader ');
  assert(suffix > 0);
  const key = body.prompt_cache_key + ':' + bytes.subarray(0, suffix).toString('base64');
  const cached = prefixes.has(key) ? 7 : 0;
  prefixes.add(key);
  res.writeHead(200, { 'Content-Type': 'text/event-stream' });
  const event = fields => res.write('data: ' + JSON.stringify(fields) + '\n\n');
  event({ choices: [{ index: 0, delta: { content: 'ok' } }] });
  event({ choices: [{ index: 0, delta: {}, finish_reason: 'stop' }] });
  event({ choices: [], usage: { prompt_tokens: 7 + body.messages.length,
    completion_tokens: 1, prompt_tokens_details: { cached_tokens: cached } } });
  res.end('data: [DONE]\n\n');
});
server.listen(0, '127.0.0.1', () => console.log('port=' + server.address().port));
