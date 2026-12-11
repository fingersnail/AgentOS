import { retryScript } from '../model-retry.mjs';

export default async function httpsRetryScript() {
  const control = { text: ['首个', '请求'], usage: { prompt_tokens: 7, completion_tokens: 3 } };
  return [control, ...await retryScript()];
}
