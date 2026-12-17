"""Cooperative scheduling through the same no_std entry as ordinary scripts."""
from pathlib import Path
import sys

from differential import exercise
from isolation import probe_lease


LIMITED = """import asyncio, sys
async def work(i):
    async with lock:
        active.append(i)
        peaks.append(len(active))
        try:
            await asyncio.sleep(0)
            return i*i
        finally:
            active.remove(i)
async def main():
    global lock
    lock = asyncio.Semaphore(int(sys.argv[1]))
    functions = [lambda i=i: work(i) for i in range(7)]
    results = await asyncio.gather(*[f() for f in functions])
    print(results, max(peaks), active)
active=[]
peaks=[]
asyncio.run(main())
"""

CANCEL = """import asyncio
async def producer(started):
    try:
        started.set()
        await asyncio.Event().wait()
    finally:
        await asyncio.sleep(0)
        with open("closed","w") as f:
            f.write("done")
async def main():
    event=asyncio.Event()
    job=asyncio.create_task(producer(event))
    await event.wait()
    print(job.cancel())
    try:
        await job
    except asyncio.CancelledError:
        print("cancelled",job.done(), job.cancelled())
asyncio.run(main())
"""

ERROR = """import asyncio
async def bad():
    await asyncio.sleep(0)
    raise ValueError("bad")
async def other():
    try:
        await asyncio.Event().wait()
    finally:
        print('cleanup')
async def main():
    jobs = [asyncio.create_task(bad()),asyncio.create_task(other())]
    try:
        await asyncio.gather(*jobs)
    except BaseException:
        for job in jobs:
            job.cancel()
        await asyncio.gather(*jobs,return_exceptions=True)
        raise
try:
    asyncio.run(main())
except ValueError as e:
    print(str(e))
"""


def main(image):
    with probe_lease():
        for limit in (1, 2, 5):
            exercise(image, ["-c", LIMITED, str(limit)])
        exercise(image, ["-"], data=CANCEL.encode())
        exercise(image, ["main.py"], {"main.py": (0o600, ERROR.encode())})
    print("5 Python coroutine differentials passed")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
