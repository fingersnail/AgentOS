import assert from 'node:assert/strict';
import { readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { createMockModel } from '../mock-model.mjs';

const dir = process.argv[2];
const { seed, steps, first_token_ms, token_interval_ms } = JSON.parse(readFileSync(join(dir, 'script.json')));
const seen = new Set();
const { server } = createMockModel(body => {
  assert.equal(body.model, 'm5-script');
  assert.equal(body.stream, true);
  assert.equal(body.stream_options?.include_usage, true);
  const i = Number(/^M5 step (\d+) seed \d+$/.exec(body.messages.at(-1)?.content)?.[1]);
  assert(Number.isSafeInteger(i) && i >= 0 && i < steps && !seen.has(i), 'unknown or duplicate model step');
  assert.deepEqual(body.messages, [{ role: 'user', content: `M5 step ${i} seed ${seed}` }]);
  seen.add(i);
  return { text: ['add', ' ', String(seed+i+1)], first_token_ms, token_interval_ms,
    usage: { prompt_tokens: 5, completion_tokens: 3 } };
}, { record: join(dir, 'requests.jsonl') });
let connections = 0;
server.on('connection', () => writeFileSync(join(dir, 'connections'), String(++connections)));
const usedSockets = new WeakSet();
let requestConnections = 0;
server.on('request', ({ socket }) => {
  if (usedSockets.has(socket)) return;
  usedSockets.add(socket);
  writeFileSync(join(dir, 'request-connections'), String(++requestConnections));
});
server.listen(0, '127.0.0.1', () => console.log('port=' + server.address().port));
