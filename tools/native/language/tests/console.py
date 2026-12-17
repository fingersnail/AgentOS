"""Interactive transcripts use real Python on pipes and a fresh guest VM."""
import sys
from pathlib import Path

from functools import partial
from differential import exercise
from isolation import probe_lease


def main(image):
    transcript = partial(exercise, image, interactive=True)
    with probe_lease():
        transcript(["-iq"], data=b"x=12\nx+1\n_*4\n")
        transcript(["-qi"], data=b"g=[1,\n2,\n3]\nsum(g)\n\n# done\n")
        transcript(["-i", "-q", "-"], data=b"def f(x):\n    return x+3\n\nf(8)\n")
        transcript(["-i", "-c", "print(1);n=40"], data=b"n+=2\nn\n")
        transcript(["-i", "code.py", "arg"], {"code.py": (0o444, b"import sys\nn=len(sys.argv)")},
                 data=b"n\nsys.argv[1]\n")
        transcript(["-iq"], data=b"for i in range(2):\n    i\n\n1;2;3\n")
        transcript(["-iq"], data=b"n=3\nn\nexit(4)\nprint(1)\n")
        transcript(["-iq"], data=b"v='''foo\nbar'''\nprint(v)\n")
        transcript(["-iq"], data=b"v=11+\\\n 3\nv")
        transcript(["-iq"], data=b"open('memo','w').write('sample')\nopen('memo').read()\n")
        transcript(["-iq"], data=b"n=8\n1/0\nn+1\n", failure=b"ZeroDivisionError")
    print("11 interactive differentials passed")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
