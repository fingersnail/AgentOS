"""Compare parameter names, defaults and postponed annotations with CPython."""
from pathlib import Path
import sys

from differential import exercise
from isolation import probe_lease


if __name__ == "__main__":
    with probe_lease():
        image = Path(sys.argv[1])
        for default in [7, 18]:
            code = f"""from __future__ import annotations
from collections.abc import Awaitable, Callable
import inspect
cap = {default}
async def collect(readers: list[Callable[[], Awaitable[int]]], size: int = cap) -> None:
    pass
cap = -1
print(collect.__name__, inspect.signature(collect))
print(inspect.iscoroutinefunction(collect), inspect.isfunction(collect))
"""
            exercise(image, ["-c", code])
        exercise(image, ["-c", """from inspect import signature
def fold(n: int, acc=1, *more, **other) -> int:
    return acc
print(signature(fold))
"""])
    print("3 function signature comparisons passed")
