"""Run class suites and heap operations against CPython and the guest."""
from pathlib import Path
import random
import sys
from differential import exercise
from isolation import probe_lease


def main(image):
    model = b"""class Item:
    padding=3
    def __init__(self,score,name):
        self.score=score
        self.name=name
    def __lt__(self,other):
        return self.score<other.score
    def __eq__(self,other):
        return self.score==other.score
    def __str__(self):
        return self.name.rjust(self.padding,'0')
"""
    code = """from model import Item
import heapq,sys
heap=[]
for i,n in enumerate(sys.argv[1:]):
    heapq.heappush(heap, Item(int(n),str(i)))
print([str(item) for item in heap])
print([str(heapq.heappop(heap)) for _ in range(len(heap))])
a=Item(2,'a')
b=Item(2,'b')
print(a==b, a is b, type(a).__name__, isinstance(a,Item), Item.__name__)
print(a,b)
a.padding=5
print(f'{a}', b, Item.padding)
"""
    rng = random.Random(81)
    with probe_lease():
        for size in (1, 9, 65):
            args = [str(rng.randrange(-6, 7)) for _ in range(size)]
            exercise(image, ["-c", code, *args], {"model.py": (0o444, model)})
        exercise(image, ["-c", """import heapq
a=[(3,2),(2,8),(2,-3)]
heapq.heapify(a)
while a:
    print(heapq.heappop(a))
"""])
        exercise(image, ["-c", """class Count:
    def value(self, n=1):
        return n+1
c=Count()
f=c.value
Count.value=lambda self,n: n-1
print(f(5),c.value(9),type(c) is Count)
"""])
        exercise(image, ["-c", """xs=[1,2]
it=enumerate(xs,start=-5)
print(next(it))
xs.append(4)
print(list(it),next(it,False),list(it))
print([(i,a,b) for i,(a,b) in enumerate(enumerate(xs))])
print(sum(i*x for i,x in enumerate(x*x for x in xs)))
"""])
        exercise(image, ["-c", """m={(2,(1,5)):4}
for key in [(2,(1,5)),(2,(1,7)),(2,(1.0,5))]:
    print(key in m,m.get(key),m.setdefault(key,0))
    m[key]+=1
print(m)
"""])
        for source, failure in (
            ("import heapq;heapq.heappop([])", b"IndexError"),
            ("class T:\n    pass\nT().missing", b"AttributeError"),
            ("class T:\n    def __init__(self): return 5\nT()", b"TypeError"),
            ("import heapq\nclass T:\n    def __lt__(self,x): raise ValueError('reject')\nheapq.heapify([T(),T()])", b"ValueError"),
        ):
            exercise(image, ["-c", source], failure=failure)
    print("11 class, heap and iteration differentials passed")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
