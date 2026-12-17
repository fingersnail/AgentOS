"""Compare cancellation outcomes, including handlers that return or fail."""
from pathlib import Path
import sys

from differential import exercise
from isolation import probe_lease

DRAIN = """import asyncio,sys
async def child():
    try:
        await asyncio.Event().wait()
    except asyncio.CancelledError:
        await asyncio.sleep(0)
        if sys.argv[1]=='fail':
            raise ValueError('cleanup')
        return 74
async def parent():
    t=asyncio.create_task(child())
    try:
        if sys.argv[2]=='one':
            result=await t
        else:
            result=await asyncio.gather(t,return_exceptions=sys.argv[2]=='catch')
        print('value',result)
    except BaseException as e:
        print('raised',type(e).__name__)
async def main():
    task=asyncio.create_task(parent())
    await asyncio.sleep(0)
    await asyncio.sleep(0)
    task.cancel()
    await task
asyncio.run(main())
"""

SIGNAL = """import asyncio, signal
async def send():
    await asyncio.sleep(0)
    signal.raise_signal(signal.SIGINT)
async def run():
    loop=asyncio.get_running_loop()
    print(loop.is_running(),loop.is_closed(),loop is asyncio.get_running_loop())
    loop.create_task(send())
    try:
        await asyncio.Event().wait()
    finally:
        await asyncio.sleep(0)
        print('clean')
try:
    asyncio.run(run())
except KeyboardInterrupt:
    print('caught')
async def other():
    return asyncio.get_running_loop()
old=asyncio.run(other())
print(old.is_running(),old.is_closed())
"""


def main(image):
    with probe_lease():
        for outcome in ("fail", "return"):
            for mode in ("one", "gather", "catch"):
                exercise(image, ["-c", DRAIN, outcome, mode])
        exercise(image, ["-"], data=SIGNAL.encode())
        exercise(image, ["-c", "import asyncio;asyncio.get_running_loop()"], failure=b"RuntimeError")
    print("8 cancellation and event loop comparisons passed")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
