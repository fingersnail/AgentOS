import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {write, read, python} from './tools.mjs';

export const sourceText = () => readFileSync(new URL('./run_tasks.py', import.meta.url), 'utf8');

export const selfCheck = `import sys, asyncio
sys.path.insert(0, '/app')
from run import run_tasks

async def check():
    active = peak = finished = 0
    async def job():
        nonlocal active, peak, finished
        active += 1
        peak = max(peak, active)
        await asyncio.sleep(.001)
        active -= 1
        finished += 1
    await run_tasks([job] * 7, 3)
    assert (active, peak, finished) == (0, 3, 7)
    started, cleaned = [], []
    ready, wait = asyncio.Event(), asyncio.Event()
    def blocking(i):
        async def run():
            started.append(i)
            if len(started) == 2:
                ready.set()
            try:
                await wait.wait()
            finally:
                await asyncio.sleep(.001)
                cleaned.append(i)
        return run
    task = asyncio.create_task(run_tasks([blocking(i) for i in range(5)], 2))
    await ready.wait()
    task.cancel()
    try:
        await task
    except asyncio.CancelledError:
        pass
    else:
        raise AssertionError('cancellation lost')
    assert started == [0, 1] and sorted(cleaned) == started

asyncio.run(check())
print('asyncio-ok')`;

export default function* cancelAsyncTasks(_input, _env, compact) {
  yield* write('/app/run.py', sourceText());
  const output = yield* python(selfCheck, compact);
  assert.equal(output.trim(), 'asyncio-ok');
  return yield* read('/app/run.py');
}
