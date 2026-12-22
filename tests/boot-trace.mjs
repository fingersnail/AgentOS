// Opt in only for isolated, single-boot diagnostics. The host and the
// launcher append to the same per-run file using Linux CLOCK_MONOTONIC.
import { randomBytes } from 'node:crypto';
import { appendFileSync } from 'node:fs';

export function beginBoot(path, timeoutMs) {
  const session = randomBytes(16).toString('hex');
  let first = true;
  let fault = false;
  let writeError;
  function event(event, fields = {}) {
    if (writeError) return;
    const row = { session, source: 'host', ns: String(process.hrtime.bigint()), event, ...fields };
    try {
      appendFileSync(path, JSON.stringify(row) + '\n', { flag: first ? 'wx' : 'a', mode: 0o600 });
      first = false;
    } catch (error) {
      if (first) throw error;
      // Finish cleanup even if the filesystem stops accepting writes.
      writeError = new Error('boot trace incomplete');
    }
  }
  event('scenario-start', { timeout_ms: timeoutMs });
  return {
    session, event,
    disk(event) {
      const target = process.env.AGENT_OS_BOOT_STAGES;
      if (!target) return;
      const row = { session, event, ns: String(process.hrtime.bigint()), pid: process.pid };
      appendFileSync(target, JSON.stringify(row) + '\n', { flag: event === 'disk-ready' ? 'a' : 'wx', mode: 0o600 });
    },
    fail(phase, kind) {
      if (fault) return;
      fault = true;
      event('failure', { phase, kind });
    },
    send(socket, data) {
      // Neither draft uploads nor control frames submit a task. Do not
      // retain the wire, identifiers or any portion of the command body.
      let message = false;
      if (typeof data === 'string') {
        try { message = JSON.parse(data)?.command?.type === 'message'; }
        catch { /* unrelated socket protocol */ }
      }
      if (message) event('submit-begin');
      socket.send(data);
      if (message) event('submit-sent');
    },
    finish() {
      event('scenario-end');
      if (writeError && !fault) throw writeError;
    },
  };
}
