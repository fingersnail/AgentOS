import assert from 'node:assert/strict';
import { on } from 'node:events';

export const network = true;

export async function run(guest) {
  await guest.expectLine('tcp-server: listening');
  const socket = await guest.tcp();
  try {
    const chunks = on(socket, 'data', { close: ['end', 'close'] });
    socket.write('host ping');
    let reply = Buffer.alloc(0);
    while (reply.length < 10) {
      const { value, done } = await chunks.next();
      assert(!done, 'TCP closed before completing the reply');
      reply = Buffer.concat([reply, value[0]]);
    }
    assert.equal(reply.toString(), 'guest pong');
    socket.end('!');
    await guest.expectLine('tcp-server: host ping / guest pong');
    await guest.expectLine('tcp-server: ok');
  } finally { socket.destroy(); }
}
