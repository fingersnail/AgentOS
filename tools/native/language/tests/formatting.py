"""Compare source-module mutation, lazy evaluation, formatting and encoded files."""
from pathlib import Path
import sys

from differential import exercise
from isolation import probe_lease


def main(image):
    with probe_lease():
        for n in (3, 8, 247):
            exercise(image, ["-c", """import model, sys
n=int(sys.argv[1])
orig=model.scale
def track(x):
    model.history.append(x)
    return orig(x)*.25
model.scale=track
model.history=[]
values=(model.score(i) for i in range(n))
print(model.history)
print('first=%.3e total=%.5f' % (next(values),sum(values)))
print('%s %d %%' % ('calls',len(model.history)))
print(all(any(i==j for j in model.history) for i in range(n)))
""", str(n)], {"model.py": (0o444, b"def scale(x): return x*x+0.25\ndef score(x): return scale(x)\n")})
        exercise(image, ["-c", """x=[0,1,2]
g=(i+j for i in x if i for j in range(n))
n=2
x.append(4)
x=[]
print(next(g), list(g))
print(any(10/y for y in [2,0]), all(y and 1/y for y in [0,1]))
print(True|False, False&True, True^True)
print('|'.join(str(i) for i in range(3)))
"""])
        exercise(image, ["-c", """import base64
with open("out","wb") as out:
    out.write(base64.b64decode(open("encoded","rb").read()))
"""], {"encoded": (0o600, b"YWJj\r\nZ!A==\n")})
        exercise(image, ["-c", r"import base64; base64.b64decode('YQ==\n',validate=True)"],
                 failure=b"binascii.Error")
        exercise(image, ["-c", "print('%s %d' % ('only',))"], failure=b"TypeError")
        exercise(image, ["-c", """x=3
def bump():
    global x
    x+=2
    return 5
print(x+bump(),bump()+x,x,0b11*0x1E,0.1+2e2)
print(next((i for i in range(4)),None))
"""])
    print("8 module, generator and encoding comparisons passed")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
