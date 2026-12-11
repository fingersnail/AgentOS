import assert from 'node:assert/strict';

export const optionalEntry = true;
export const realModel = true;

export async function run(guest) {
  const start = 'model-real: reply ';
  const reply = await guest.expectLine(/^model-real: reply /);
  if (!reply.slice(start.length).trim()) {
    const continuation = await guest.expectLine(/\S/);
    assert(!continuation.startsWith('model-real: usage '), 'empty provider reply');
  }
  await guest.expectLine(/^model-real: usage Usage \{ input_tokens: \d+, cached_input_tokens: \d+, output_tokens: [1-9]\d* \}$/);
  await guest.expectLine('model-real: ok');
}
