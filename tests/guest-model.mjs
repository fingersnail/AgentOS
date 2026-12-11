import { AsyncLocalStorage } from 'node:async_hooks';
import { once } from 'node:events';
import { createMockModel } from './mock-model.mjs';

// Each nested boot inherits only its own scenario's private model listener.
export const guestModelPort = new AsyncLocalStorage();
export async function withGuestModel(script, run, { port = 0, beforeReply } = {}) {
  const failure = Promise.withResolvers();
  const { server, requests } = createMockModel(script, { onScriptError: failure.reject, beforeReply });
  server.listen(port, '127.0.0.1');
  await once(server, 'listening');
  const actual = server.address().port;
  try { return await Promise.race([failure.promise, guestModelPort.run(actual, () => run(requests, actual, server))]); }
  finally {
    await new Promise(resolve => {
      server.close(resolve);
      server.closeAllConnections();
    });
  }
}
