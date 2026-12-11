// The diagnostic recorder and browser observer share one directory per functional run.
import {createHash, randomUUID} from 'node:crypto';
import {linkSync, readFileSync, readdirSync, unlinkSync, watch, writeFileSync} from 'node:fs';
import {join} from 'node:path';

export const fixedDivergence = Symbol('fixed-divergence');

export function publishDivergence(directory, receipt) {
  const temp = join(directory, randomUUID() + '.tmp');
  const final = join(directory, receipt.lane + '.json');
  writeFileSync(temp, JSON.stringify(receipt) + '\n', {flag:'wx'});
  try {
    // Concurrent model connections retain the first completed rejection.
    linkSync(temp, final);
  } catch (error) {
    if (error.code !== 'EEXIST') throw error;
  } finally {
    unlinkSync(temp);
  }
}

export function divergenceSocket(socket, directory, script) {
  const queue = [], seen = new Set();
  let notify, failure, reading = false, closed = false;
  function push(event) {
    if (!closed) {
      queue.push(event);
      notify?.();
    }
  }
  function fail(error) {
    failure = error;
    notify?.();
  }
  function load(name) {
    if (!/^(0|[1-9]\d*)\.json$/.test(name) || seen.has(name)) return;
    const data = JSON.parse(readFileSync(join(directory, name), 'utf8'));
    const {result, ...receipt} = data;
    if (name !== receipt.lane + '.json' || receipt.script_sha256 !== script ||
        typeof result !== 'string' || Buffer.byteLength(result) !== receipt.result_bytes ||
        createHash('sha256').update(result).digest('hex') !== receipt.result_sha256)
      throw new Error('invalid first-divergence receipt');
    seen.add(name);
    push({[fixedDivergence]:receipt});
  }
  const watcher = watch(directory, (_event, name) => {
    try {
      if (name) load(name);
      else readdirSync(directory).forEach(load);
    } catch (error) { fail(error); }
  });
  watcher.on('error', fail);
  try { readdirSync(directory).forEach(load); }
  catch (error) { watcher.close(); throw error; }
  return {
    send: raw => socket.send(raw),
    async receive() {
      if (!reading) {
        reading = true;
        Promise.resolve().then(() => socket.receive()).then(raw => push({raw}), fail);
      }
      while (!queue.length) {
        if (failure) throw failure;
        await new Promise(resolve => { notify = resolve; });
        notify = undefined;
      }
      const event = queue.shift();
      if (event[fixedDivergence]) return event;
      reading = false;
      return event.raw;
    },
    close() { closed = true; watcher.close(); }
  };
}
