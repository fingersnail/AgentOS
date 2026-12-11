import assert from 'node:assert/strict';
import { appendFile } from 'node:fs/promises';
import { withGuestModel } from './guest-model.mjs';
import { withProxy } from './guest-tls.mjs';

export function loadSequence(agents, limit, retry) {
  return async (boot, context) => {
    const ids = [], arrivals = [];
    let open = 0, peak = 0, rateLimitedAt;
    function respond(request) {
      const prompt = request.messages.find(m => m.role === 'user')?.content;
      const match = /^model-load (\d+)$/.exec(prompt);
      assert(match, 'missing numbered Agent request');
      ids.push(Number(match[1]));
      arrivals.push(performance.now());
      if (retry && ids.length === 1) return { retry_after: 1 };
      return { text: match[1], usage: { prompt_tokens: 1, completion_tokens: 1 } };
    }
    return withGuestModel(respond, async (_, port, server) => {
      server.keepAliveTimeout = 120000;
      server.on('connection', socket => {
        peak = Math.max(peak, ++open);
        socket.once('close', () => open--);
      });
      server.on('request', (_, res) => res.once('finish', () => {
        if (res.statusCode === 429) rateLimitedAt = performance.now();
      }));
      const row = await withProxy(context, port, async config => {
        await appendFile(config, 'agentos.model_io=1\nLOAD_TOKENS=1\n' +
          `LOAD_AGENTS=${agents}\nMODEL_QUEUE_LIMIT=${agents}\nMODEL_IN_FLIGHT=${limit}\nMODEL_IDLE_LIMIT=${limit}\n`);
        return boot('model-load', async guest => {
          await guest.expectLine('model-load begin');
          await guest.sendLine('');
          await guest.expectLine('model-load end');
          await guest.sendLine('');
          const line = await guest.expectLine(/^model-load result \{/);
          await guest.expectLine('model-load: ok');
          return JSON.parse(line.slice('model-load result '.length));
        }, { config });
      });
      assert.deepEqual([row.n, row.admitted, row.completed, row.rejected, row.output_tokens], [agents, agents, agents, 0, agents]);
      const sequence = Array.from({ length: agents }, (_, i) => i);
      const successful = retry ? ids.slice(1) : ids;
      assert.deepEqual([...successful].sort((a, b) => a - b), sequence, 'one successful reply per caller');
      assert.equal(row.requests_sent, ids.length);
      if (retry) {
        assert.deepEqual(ids, [0, ...sequence], 'provider dispatch order after 429');
        assert(Number.isFinite(rateLimitedAt) && arrivals[1] - rateLimitedAt >= 1000,
          'next request arrived ' + (arrivals[1] - rateLimitedAt) + ' ms after 429');
      } else {
        assert(peak > 0 && peak <= limit, 'provider peak open connections ' + peak + ', limit ' + limit);
        assert(row.connections > 0 && row.connections <= limit, 'guest connections ' + row.connections + ', limit ' + limit);
      }
      return { ...row, provider_ids: new Set(successful).size, provider_peak_connections: peak, limit };
    }, { port: 0 });
  };
}
