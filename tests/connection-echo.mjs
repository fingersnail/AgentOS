import assert from 'node:assert/strict';
import { withEchoConfig } from './guest-tls.mjs';

export function echoSequence(transport) {
  return (boot, context) => withEchoConfig(context, transport, async config => {
    const result = await boot('bench-connections', async guest => {
      await guest.expectLine(new RegExp('^connections-established: n=1024 transport=' + transport + ' '));
      await guest.expectLine(new RegExp('^connections-ready: n=1024 transport=' + transport + ' '));
      return guest.expectLine(/^connections-result: /);
    }, { config });
    const row = Object.fromEntries(result.split(' ').slice(1).map(field => field.split('=')));
    assert.equal(row.transport, transport);
    assert.equal(Number(row.n), 1024);
    const min = Number(row.min), max = Number(row.max), total = Number(row.echo_bytes);
    assert(min >= 1024 && max >= min && total >= 1024 * min && total <= 1024 * max,
      'verified echo bytes across all 1024 flows: ' + result);
  });
}
