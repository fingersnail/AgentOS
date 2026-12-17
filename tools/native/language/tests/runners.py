"""Compare repeated runs, loop ownership and real file-backed introspection."""
from pathlib import Path
import sys

from differential import exercise
from isolation import probe_lease


REUSE = """import asyncio, sys
async def consume(gate):
    try:
        await gate.wait()
        print('released')
        return 42
    finally:
        await asyncio.sleep(0)
        print('finished')
async def start(gate):
    return asyncio.create_task(consume(gate))
async def finish(gate, task):
    gate.set()
    result = await task
    print(result)
holder = asyncio.Runner()
holder.close()
with holder as r:
    loop = r.get_loop()
    gate = asyncio.Event()
    t = r.run(start(gate))
    print(loop is r.get_loop(), loop.is_running(), loop.is_closed(), t.done())
    if sys.argv[1]=='finish':
        r.run(finish(gate,t))
    print(t.done(),t.cancelled())
print(t.done(),t.cancelled(),loop.is_closed())
r.close()
try:
    r.get_loop()
except RuntimeError:
    print("closed")
"""

ISOLATE = """import asyncio
async def produce(gate):
    await gate.wait()
    return 3
async def launch(gate):
    return asyncio.create_task(produce(gate))
async def use(task):
    try:
        n = await task
        print(n)
    except RuntimeError:
        print("other loop")
with asyncio.Runner() as r, asyncio.Runner() as s:
    gate=asyncio.Event()
    t=r.run(launch(gate))
    s.run(use(t))
    print(t.done())
    gate.set()
    r.run(use(t))
"""

SIGINT = """import asyncio, signal
async def interrupt():
    try:
        signal.raise_signal(signal.SIGINT)
        await asyncio.sleep(0)
    finally:
        print("clean")
async def ready():
    return 9
with asyncio.Runner() as runner:
    try:
        runner.run(interrupt())
    except KeyboardInterrupt:
        print("caught")
    print(runner.run(ready()))
"""

CONTEXT = """class C:
    def __enter__(self):
        print("open")
        return 7
    def __exit__(self, kind, value, traceback):
        print(kind.__name__)
        return True
with C() as n:
    print(n)
    raise ValueError("handled")
with C() as n, open("missing"):
    pass
print("closed")
"""

SOURCE = '''import inspect
class Store:
    def query(self,
              x=3):
        # Keep these comments and indentation
        return "result"  # end

    def other(self):
        pass

def enclosing():
    def query(n=2): return n
    return query
print(inspect.getsource(Store.query))
print(inspect.getsource(Store().query))
print(inspect.signature(Store().query))
print(inspect.getsource(enclosing()))
'''


if __name__ == "__main__":
    with probe_lease():
        image = Path(sys.argv[1])
        for action in ("finish", "cancel"):
            exercise(image, ["-c", REUSE, action])
        for source in (ISOLATE, SIGINT, CONTEXT):
            exercise(image, ["-"], data=source.encode())
        for end in ("\r\n", "\n"):
            exercise(image, ["-c", "import functions"], {
                "functions.py": (0o400, SOURCE.replace("\n", end).encode())})
        exercise(image, ["-c", "import inspect;inspect.getsource(len)"], failure=b"TypeError")
        exercise(image, ["-c", """import asyncio, inspect
for fn in [asyncio.Runner.run, asyncio.Runner._on_sigint]:
    source = inspect.getsource(fn)
    print(fn.__name__, fn.__name__ in source, "def " in source)
"""])
    print("9 runner and inspection comparisons passed")
