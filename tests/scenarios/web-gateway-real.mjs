import { randomUUID } from 'node:crypto';
import { firefox, gatewayReplies } from '../fixtures/firefox.mjs';

export const explicitOnly = true, guestProbes = false, network = true, realModel = true;
export const diskMiB = 128, memoryMiB = 512, timeoutSeconds = 150;
export const paths = ['agents/conversation', 'agents/install', 'components/webgw', 'components/model',
  'tests/fixtures/demo-browser.py', 'tests/fixtures/firefox.mjs'];

export async function runSequence(boot, { signal }) {
  await firefox(['--available'], signal);
  const reply = '网页已连接 ' + randomUUID().slice(0, 8);
  const prompt = `请只回复引号内的文字，保留空格：“${reply}”`;
  await boot('web-gateway', async guest => {
    await gatewayReplies(guest, [{ prompt, reply }], signal);
    await guest.sendLine('quit');
  });
}
