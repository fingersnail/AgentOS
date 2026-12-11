import { withClientConfig } from '../guest-tls.mjs';

export const optionalEntry = true;
export const paths = ['tests/guest-tls.mjs', 'tools/tls-client.py', 'tests/fixtures/tls-client-config.py'];

export async function runSequence(boot, context) {
  await withClientConfig(context, (config, length) => boot('tls-client', async guest => {
    await guest.expectLine('tls-client: config present=true bytes=' + length);
    await guest.expectLine('tls-client: local status=200 body=ok');
    await guest.expectLine('tls-client: reject hostname=HostnameMismatch');
    await guest.expectLine('tls-client: reject expired=InvalidCertificate');
    await guest.expectLine(/^tls-client: handshake_ns=[1-9]\d* write_bytes=[1-9]\d* read_bytes=[1-9]\d*$/);
    await guest.expectLine('tls-client: ok');
  }, { config }));
}
