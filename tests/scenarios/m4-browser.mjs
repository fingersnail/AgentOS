import assert from 'node:assert/strict';
import { mkdtemp } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { demoBoot } from '../demo.mjs';
import { averages, clickReply, csv, prompt } from '../model-scripts/demo.mjs';
import { firefox } from '../fixtures/firefox.mjs';
import { paths as demoPaths } from './m4-demo.mjs';

export const network = true;
export const optionalEntry = true;
export const timings = true;
export const paths = [...demoPaths, 'tests/fixtures/demo-browser.py', 'tests/fixtures/firefox.mjs'];

export async function runBrowser(boot, { signal, measureTimings }, trace) {
  await firefox(['--available'], signal);
  const result = await demoBoot(boot, async guest => {
    const home = await guest.http('/');
    assert.equal(home.status, 200);
    const dir = await mkdtemp(join(tmpdir(), 'agent-os-chart-'));
    const path = join(dir, 'click.png');
    const { values, firefoxTimes } = JSON.parse(await firefox([home.url, path,
      JSON.stringify({ prompt, reply: clickReply, values: averages(csv) })], signal));
    console.log('Firefox screenshot ' + path);
    if (!trace) return { values };
    const socket = await guest.websocket('/ws/v1');
    let original, current, clicked;
    try {
      for (;;) {
        const m = JSON.parse(await socket.receive());
        if (m.type === 'original' && m.text === prompt) original = m.message;
        if (m.type === 'projection' && m.kind === 'reply' && m.text === clickReply) clicked = m.message;
        if (m.type === 'current') current = m.display?.revision;
        if (m.type === 'ready') break;
      }
    } finally { socket.close(); }
    assert(original && original === clicked, 'Firefox click reply missing from original message history');
    return { original, current, values, firefoxTimes };
  }, measureTimings, trace);
  return result.timings;
}

export async function runSequence(boot, options) {
  return runBrowser(boot, options, true);
}
