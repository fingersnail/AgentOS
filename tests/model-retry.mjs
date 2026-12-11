import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { isDeepStrictEqual } from 'node:util';

const fixture = new URL('./guest-probes/model-interop/fixtures/retry-stream.json', import.meta.url);
export const retryScript = async () => JSON.parse(await readFile(fixture, 'utf8'));

export async function expectCompletion(guest, name, completed) {
  for (const delta of completed.text) await guest.expectLine(name + ': progress ' + delta);
  await guest.expectLine(name + ': context ' + completed.text.join(''));
  const { prompt_tokens, completion_tokens } = completed.usage;
  await guest.expectLine(`${name}: usage Usage { input_tokens: ${prompt_tokens}, cached_input_tokens: 0, output_tokens: ${completion_tokens} }`);
}

export async function expectRetry(guest, name, [, interrupted, completed]) {
  const retry = new RegExp('^' + name + ': retry ');
  await guest.expectLine(retry);
  await guest.expectLine(name + ': progress ' + interrupted.text[0]);
  await guest.expectLine(retry);
  await expectCompletion(guest, name, completed);
}

export function checkRetryRequests(requests) {
  assert.equal(requests.length, 3, 'expected 429, interrupted SSE and one completed attempt');
  const [first, second, third] = requests;
  assert.equal(first.stream, true);
  assert.equal(first.stream_options?.include_usage, true);
  assert(first.messages.some(m => m.role === 'user'));
  assert(typeof first.prompt_cache_key === 'string' && first.prompt_cache_key.length > 0);
  assert(isDeepStrictEqual(first, second), 'retry changed the request after 429');
  assert(isDeepStrictEqual(first, third), 'interrupted output entered the retry request');
}
