import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';

export const guestProbes = true;
export const paths = ['tests/guest-probes/src/http.rs'];
export const network = true;

export async function run(guest) {
  await guest.expectLine('net-http-ws: ready');
  const response = await guest.http('/');
  assert.equal(response.status, 200);
  assert.match(response.headers.get('content-type') ?? '', /^text\/plain\b/i);
  assert.equal(await response.text(), 'agent-os HTTP echo\n');
  const socket = await guest.websocket('/echo');
  try {
    const message = '测试回显 ' + randomUUID();
    socket.send(message);
    assert.equal(await socket.receive(), message);
  } finally { socket.close(); }
  await guest.sendLine('quit');
  await guest.expectLine('net-http-ws: ok');
}
