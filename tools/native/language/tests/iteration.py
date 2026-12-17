"""Check lazy generator boundaries, exceptions, closure state and FIFO order."""
from pathlib import Path
import sys

from differential import exercise
from isolation import probe_lease


def main(image):
    with probe_lease():
        for n in (2, 4, 9):
            exercise(image, ["-c", """from collections import deque
import sys
def source(n):
    q=deque([1])
    while q:
        i=q.popleft()
        yield i
        if i<n:
            q.append(2*i)
            q.append(2*i+1)
n=int(sys.argv[1])
g=source(n)
for v in g:
    if v==n:
        break
print(v,list(g),next(g, None))
print(sum(source(n)))
print([x*y for x in source(n) for y in source(2) if x!=y])
""", str(n)])
        exercise(image, ["-c", """def make(n):
    def seq():
        try:
            for i in range(n):
                print('enter',i)
                yield i
        finally:
            print('release')
    return seq()
g=make(9)
print(any(g),next(g),5 in g)
g.close()
g.close()
print(next(g,'end'))
"""])
        exercise(image, ["-c", """def fail():
    yield 3
    raise ValueError('after first result')
g=fail()
print(next(g))
try:
    next(g)
except ValueError:
    print('failed', next(g,'end'))
"""])
        exercise(image, ["-c", """from collections import deque
a=deque((1,2))
a.appendleft(8)
a.append(11)
print(a.popleft(),len(a),a.pop(),list(a))
a.clear()
a.popleft()"""], failure=b"IndexError")
        exercise(image, ["-c", """it=iter(range(11))
for x in it:
    if x==3: break
print(next(it), all(it), next(it,None))
"""])
    print("7 iteration comparisons passed")


if __name__ == '__main__':
    main(Path(sys.argv[1]))
