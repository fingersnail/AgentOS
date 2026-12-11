// The accepted TCP socket stays paused for Node reads. recvmsg supplies the
// timestamp of the last request byte; this same socket writes the response.
import {createHash} from 'node:crypto';
import {closeSync, createWriteStream, openSync, readFileSync, writeFileSync, writeSync} from 'node:fs';
import {join} from 'node:path';
import {isUtf8} from 'node:buffer';
import {createRequire} from 'node:module';
import {createConnection, createServer} from 'node:net';
import {once} from 'node:events';
import {createInterface} from 'node:readline';
import {setTimeout as sleep} from 'node:timers/promises';
import {fixedDecision} from '../../tests/guest-probes/workloads/terminal/serve.mjs';
import {waitCheckpoints} from './shell-continuation.mjs';
import {fileDecision} from './file-decision.mjs';
import {publishDivergence} from './fixed-divergence.mjs';
import {normalizedId} from './fixed-id.mjs';

const [modulePath, listenFd, codecAddress, shard, count, model, mode, scratch, seconds] = process.argv.slice(2);
const plans = process.env.Q1_FIXED_FILE_PLANS ? JSON.parse(readFileSync(process.env.Q1_FIXED_FILE_PLANS,'utf8')) : null;
const divergenceDir = process.env.Q1_FIXED_DIVERGENCES;
const diagnoseTools = Boolean(divergenceDir) && process.env.Q1_FIXED_DIVERGENCE_SCOPE !== 'delivery';
const checkpoints = waitCheckpoints(scratch);
const decide = plans ? (raw, model, begin) => fileDecision(plans,raw,model,begin,Date.now(),checkpoints,diagnoseTools) : fixedDecision;
const shardCount = Number(count);
const timeout = Number(seconds);
const activity = openSync(join(scratch, shard + '.activity'), 'w');
const slot = Buffer.alloc(8);
const rx = createRequire(import.meta.url)(modulePath);
const now = process.hrtime.bigint;
const success = 'HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n';
let nextConnection = 1 + Number(shard);
const jobs = new Map();
let stopping = false;
let active = 0;
let accepted = 0;

function markIdle(time) {
  slot.writeBigInt64LE(time);
  writeSync(activity, slot, 0, slot.length, 0);
}

async function drained() {
  const since = now(), deadline = since + BigInt(Math.ceil(timeout * 1e9));
  while (now() < deadline) {
    const cutoff = now() - 500_000_000n;
    let quiet = since <= cutoff;
    for (let i = 0; quiet && i < shardCount; i++) {
      const stamp = readFileSync(join(scratch, i + '.activity')).readBigInt64LE(0);
      quiet = stamp > 0n && stamp <= cutoff;
    }
    if (quiet) return true;
    await sleep(50);
  }
  return false;
}
const journal = createWriteStream(join(scratch, shard + '.direct'), {highWaterMark: 4 * 1024 * 1024});

// Batch consecutive records into writev calls. Bound retained bodies and flush the
// last short batch on shutdown before the independent encoder opens this file.
journal.cork();
let buffered = 0, draining;
async function capture(request, raw, meta, receipt) {
  const line = JSON.stringify({request, meta, receipt}) + '\n';
  journal.write(line);
  const ready = journal.write(raw);
  buffered += raw.length + Buffer.byteLength(line);
  if (draining) return draining;
  if (ready && buffered < 512 * 1024) return;
  buffered = 0;
  if (!ready) {
    draining = once(journal, 'drain').then(() => {
      draining = undefined;
      journal.cork();
    });
  }
  journal.uncork();
  if (!draining) journal.cork();
  return draining;
}

function write(socket, data) {
  return new Promise((resolve, reject) => socket.write(data, err => err ? reject(err) : resolve()));
}

// Peek only far enough to find Content-Length, then let the body read consume
// exactly this request. The timestamp must never come from a pipelined successor.
async function nextHeader(fd) {
  let prefix = Buffer.alloc(0);
  while (prefix.length < 65536) {
    const [peek] = await rx.read(fd, 4096, true);
    if (!peek.length) return null;
    const bytes = prefix.length ? Buffer.concat([prefix, peek]) : peek;
    const split = bytes.indexOf('\r\n\r\n');
    if (split >= 0 && split < 65536) {
      return {head: bytes.toString('latin1', 0, split), unread: split + 4 - prefix.length};
    }
    const [consumed] = await rx.read(fd, peek.length);
    prefix = Buffer.concat([prefix, consumed]);
  }
  throw new Error('HTTP headers too large');
}

async function handle(socket) {
  socket.setNoDelay(true);
  const fd = socket._handle.fd;
  const history = {};
  const connection = nextConnection;
  nextConnection += shardCount;
  let codec, lines;
  async function encoder() {
    if (codec) return;
    codec = createConnection({path: '\0' + codecAddress});
    codec.on('error', () => socket.destroy());
    socket.on('error', () => codec.destroy());
    lines = createInterface({input: codec, crlfDelay: Infinity})[Symbol.asyncIterator]();
    await once(codec, 'connect');
  }
  const tell = obj => codec.write(JSON.stringify(obj) + '\n');
  async function response() {
    const {value, done} = await lines.next();
    if (done) throw new Error('fixed encoder closed');
    return JSON.parse(value);
  }
  let working = false;
  try {
    while (!stopping) {
      const header = await nextHeader(fd);
      if (!header) return;
      const {head} = header;
      const [method, path, version] = head.split('\r\n', 1)[0].split(' ');
      if (method === 'GET' && path === '/drain') {
        await rx.read(fd, header.unread);
        if (await drained()) {
          await write(socket, 'HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n');
        } else {
          await encoder();
          tell({op:'reject', code:504, reason:'model requests did not drain'});
          await write(socket, (await response()).head);
        }
        return;
      }
      const route = /^\/(?:(task-[\w-]+)\/)?v1\/chat\/completions$/.exec(path);
      if (method !== 'POST' || !route) {
        await rx.read(fd, header.unread);
        await encoder();
        tell({op:'reject', code:404, reason:'unknown model route'});
        await write(socket, (await response()).head);
        return;
      }
      const length = Number(/^content-length:[ \t]*(\d+)[ \t]*$/im.exec(head)?.[1]);
      if (!Number.isSafeInteger(length) || length <= 0 || length > 64 * 1024 * 1024) {
        await rx.read(fd, header.unread);
        await encoder();
        tell({op:'reject', code:400, reason:'invalid request length'});
        await write(socket, (await response()).head);
        return;
      }
      const request = {op:'request', size:length, lane:route[1] ?? 'guest', connection, port:socket.remotePort};
      working = true;
      if (!active++) markIdle(0n);
      let recording = false;
      async function recordBody(raw) {
        if (recording) return;
        await encoder();
        tell(request);
        codec.write(raw);
        recording = true;
      }
      const chunks = [];
      let size = 0, skip = header.unread, stamp;
      while (size < length) {
        const [data, when] = await rx.read(fd, Math.min(skip + length - size, 128 * 1024));
        if (!data.length) {
          await recordBody(Buffer.concat(chunks, size));
          return;
        }
        const part = data.subarray(skip);
        skip -= Math.min(skip, data.length);
        if (!part.length) continue;
        stamp = when;
        chunks.push(part);
        size += part.length;
      }
      const readDone = now();
      const received = readDone + stamp - rx.realtime();
      const raw = chunks.length === 1 ? chunks[0] : Buffer.concat(chunks, length);
      const begin = Number(now());
      const cpuStart = process.cpuUsage();
      let result, reason, divergence;
      try {
        try {
          if (!isUtf8(raw)) throw new SyntaxError('request needs decoding');
          result = decide(raw, model, begin, history);
        } catch (err) {
          if (!(err instanceof SyntaxError)) throw err;
          // The recorder also accepts BOMs and UTF-16/32 input. Its normalized
          // JSON is authoritative for requests outside the UTF-8 fast path.
          await recordBody(raw);
          tell({op:'normalized'});
          const normalized = await response();
          if ('error' in normalized) throw new Error(normalized.error);
          result = decide(Buffer.from(normalized.wire), model, begin);
        }
      } catch (err) {
        reason = err.message;
        divergence = err.fixedDivergence;
      }
      const cpu = process.cpuUsage(cpuStart);
      const decisionEnd = Number(now());
      if (result?.observation.shell_control) result.observation.encoder_cpu_us = cpu.user + cpu.system;
      const meta = {read_complete_ns:Number(readDone), start_ns:Number(received),
        socket_received_realtime_ns:stamp.toString(), begin_ns:begin, decision_end_ns:decisionEnd};
      if (!result) {
        await recordBody(raw);
        const observation = {error:reason, begin_ns:begin, end_ns:decisionEnd};
        if (divergence) {
          const {result:_result, ...summary} = divergence;
          observation.fixed_divergence = summary;
        }
        tell({...meta, reason, observation});
        await write(socket, (await response()).head);
        if (divergence && divergenceDir)
          publishDivergence(divergenceDir, {...divergence, reason, decision_ns:decisionEnd,
            rejection_sent_ns:Number(now()), request_sha256:createHash('sha256').update(raw).digest('hex')});
        return;
      }
      const parts = result.parts();
      const id = !recording && mode === 'none' ? normalizedId(raw, result, history) : null;
      Object.assign(meta, {observation:{...result.observation,end_ns:decisionEnd}, parts});
      if (id !== null) {
        // At zero injected delay every SSE frame is ready on the same turn.
        // Write a single HTTP chunk and keep its SSE boundaries intact.
        const payload = parts.join(id);
        const bytes = Buffer.from(success + Buffer.byteLength(payload).toString(16) + '\r\n' + payload + '\r\n0\r\n\r\n');
        const release = now();
        meta.release_start_ns = Number(release);
        meta.release_realtime_ns = rx.realtime().toString();
        const receipt = {actual:[], produced_ns:Number(release)};
        try {
          const sent = socket.writableLength === 0 ? rx.trySend(fd, bytes) : 0;
          if (sent < bytes.length) await write(socket, bytes.subarray(sent));
          const end = now();
          receipt.last_write_realtime_ns = rx.realtime().toString();
          receipt.end_ns = Number(end);
          receipt.actual = Array(parts.length).fill(Number(end - release));
          receipt.forwarded = createHash('sha256').update(payload).digest('hex');
        } catch (err) {
          Object.assign(receipt, {reason:err.message, end_ns:Number(now())});
          throw err;
        } finally {
          await capture(request, raw, meta, receipt);
        }
      } else {
        const release = now();
        meta.release_start_ns = Number(release);
        meta.release_realtime_ns = rx.realtime().toString();
        socket.write(success);
        await recordBody(raw);
        tell(meta);
        const batch = await response();
        if (batch.error) throw new Error(batch.error);
        const receipt = {actual:[]};
        const hash = createHash('sha256');
        try {
          for (let i=0; i<batch.frames.length;) {
            const target = batch.targets[i], packets = [], first = i;
            do {
              const frame = batch.frames[i++];
              packets.push(Buffer.byteLength(frame).toString(16), '\r\n', frame, '\r\n');
              hash.update(frame);
            } while (i < batch.frames.length && batch.targets[i] === target);
            const due = release + BigInt(target);
            while (now() < due) await sleep(Math.max(1, Math.ceil(Number(due - now()) / 1e6)));
            if (i === batch.frames.length) packets.push('0\r\n\r\n');
            await write(socket, Buffer.from(packets.join('')));
            const end = now();
            receipt.last_write_realtime_ns = rx.realtime().toString();
            for (let j=first; j<i; j++) receipt.actual.push(Number(end - release));
            receipt.end_ns = Number(end);
          }
          receipt.forwarded = hash.digest('hex');
        } catch (err) {
          Object.assign(receipt, {reason:err.message, end_ns:Number(now())});
          throw err;
        } finally {
          tell(receipt);
        }
      }
      working = false;
      if (!--active) markIdle(now());
      if (version !== 'HTTP/1.1' || /^connection:[ \t]*close[ \t]*$/im.test(head)) return;
    }
  } finally {
    if (working && !--active) markIdle(now());
    codec?.end();
    socket.end(() => socket.destroy());
  }
}

const server = createServer({pauseOnConnect:true, noDelay:true}, socket => {
  accepted++;
  const job = handle(socket).catch(err => { console.error('fixed gateway:', err.message); socket.destroy(); })
    .finally(() => jobs.delete(socket));
  jobs.set(socket, job);
});
process.once('SIGTERM', async () => {
  stopping = true;
  server.close();
  for (const socket of jobs.keys()) if (socket._handle) rx.stopReading(socket._handle.fd);
  await Promise.all(jobs.values());
  journal.end();
  await once(journal, 'close');
  closeSync(activity);
  writeFileSync(join(scratch, shard + '.connections'), String(accepted));
  process.disconnect();
});
await once(journal, 'open');
markIdle(now());
server.listen({fd:Number(listenFd)}, () => process.send('ready'));
