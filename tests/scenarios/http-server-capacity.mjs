import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { request } from 'node:http';
import { join } from 'node:path';

export const guestProbes = true;
export const network = true;
export const paths = ['tests/guest-probes/src/http.rs', 'components/net', 'iface/http', 'components/webgw', 'agents/install/src/demo/readiness.rs'];

// Read the HTTP rejection itself. The browser WebSocket API hides its status.
function upgradeStatus(port) {
  return new Promise((resolve, reject) => {
    const req = request({host: '127.0.0.1', port, path: '/echo', agent: false, headers: {
      Connection: 'Upgrade', Upgrade: 'websocket', 'Sec-WebSocket-Version': '13',
      'Sec-WebSocket-Key': 'dGhlIHNhbXBsZSBub25jZQ==',
    }}, response => {
      response.resume();
      response.once('end', () => resolve(response.statusCode));
      response.once('error', reject);
    });
    req.once('upgrade', (response, socket) => { socket.destroy(); resolve(response.statusCode); });
    req.once('error', reject);
    req.end();
  });
}

export async function runSequence(boot, {directory}) {
  const config = join(directory, 'http-capacity.cfg');
  const limit = 16;
  await writeFile(config, `HTTP_LISTEN_BACKLOG=4\nHTTP_MAX_CONNECTIONS=1\nHTTP_MAX_WEBSOCKETS=${limit}\nHTTP_KEEP_ALIVE_MS=25\n`);
  await boot('net-http-ws', async guest => {
    await guest.expectLine('net-http-ws: ready');
    const peers = [];
    try {
      for (let i = 0; i < limit; i++) {
        peers.push(await guest.websocket('/echo'));
        guest.observe('open WebSockets ' + peers.length);
      }
      const status = await upgradeStatus(await guest.resolveGateway());
      assert.equal(status, 503);
      const response = await guest.http('/', {headers: {Connection: 'close'}});
      assert.equal(response.status, 200);
      assert.equal(await response.text(), 'agent-os HTTP echo\n');
      for (const [i, peer] of peers.entries()) {
        const message = 'peer ' + i;
        peer.send(message);
        assert.equal(await peer.receive(), message);
      }
      guest.observe(`${peers.length} echoes, excess upgrade ${status}, concurrent HTTP ${response.status}`);
    } finally {
      for (const peer of peers) peer.close();
    }
    await guest.sendLine('quit');
    await guest.expectLine('net-http-ws: ok');
  }, {config});
  await boot('m4-demo', async guest => {
    await guest.expectLine('webgw: ready');
    const idle = await guest.tcp();
    const chunks = [];
    idle.write('GET / HTTP/1.1\r\nHost: localhost\r\n\r\n');
    // No client close or second request wakes the gateway while this socket is idle.
    for await (const chunk of idle) chunks.push(chunk);
    const wire = Buffer.concat(chunks).toString('utf8');
    assert.match(wire, /^HTTP\/1\.1 200 /);
    assert.match(wire, /<textarea\b/i);
    const response = await guest.http('/', {headers: {Connection: 'close'}});
    assert.equal(response.status, 200);
    await response.arrayBuffer();
    guest.observe('idle keep-alive closed and the only HTTP slot accepted a new request');
    await guest.sendLine('quit');
    await guest.expectLine('m4-demo: ok');
  }, {config});
}
