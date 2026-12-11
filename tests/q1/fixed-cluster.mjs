// Node hands each worker the accepted TCP descriptor. Requests and responses
// go between that worker and its peer on the original timestamped socket.
import cluster from 'node:cluster';
import {once} from 'node:events';
import {fileURLToPath} from 'node:url';

const [modulePath, fd, model, mode, scratch, timeout, ...addresses] = process.argv.slice(2);
cluster.schedulingPolicy = cluster.SCHED_RR;
const workers = [];
let stopping = false;
function stop() {
  if (stopping) return;
  stopping = true;
  for (const worker of workers) if (!worker.isDead()) worker.process.kill('SIGTERM');
}
process.once('SIGTERM', stop);
cluster.on('exit', (worker, code) => {
  if (code || !stopping) {
    process.exitCode = 1;
    console.error('fixed model worker', worker.id, 'exited', code);
    stop();
  }
});
const listener = fileURLToPath(new URL('./fixed-listener.mjs', import.meta.url));
await Promise.all(addresses.map((address, shard) => {
  cluster.setupPrimary({exec:listener, args:[modulePath, fd, address, String(shard),
    String(addresses.length), model, mode, scratch, timeout]});
  const worker = cluster.fork();
  workers.push(worker);
  return once(worker, 'message').then(([message]) => {
    if (message !== 'ready') throw new Error('fixed model worker failed to listen');
  });
}));
process.stdout.write(JSON.stringify(workers.map(w => w.process.pid)) + '\n');
