"""Compare fresh, public Python programs in the isolated QEMU probe and CPython."""
import base64
import json
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile
from isolation import probe_lease
from probe import boot

def encode(b):
    return base64.b64encode(b).decode()

def exercise(image, args, files=None, data=b'', failure=None, *, interactive=False):
    with tempfile.TemporaryDirectory() as d:
        root = Path(d)
        original = {}
        for path,(mode,content) in (files or {}).items():
            f = root / path
            f.write_bytes(content)
            f.chmod(mode)
            original[str(f)] = dict(mode=mode, data_b64=encode(content))
        request = dict(v=1, argv=['python3',*args], cwd=d, env={'TAG':'violet'},
                       stdin_b64=encode(data), files=original, dirs={d:0o700})
        expected = subprocess.run([sys.executable, '-B',*args], input=data, cwd=d, env=dict(request['env'], PYTHONPATH=os.environ.get('PYTHONPATH',''), OPENBLAS_NUM_THREADS='1'),capture_output=True,timeout=15,umask=0o022)
        got = json.loads(boot(image,json.dumps(request).encode(),15))
        out, err = (base64.b64decode(got[k+'_b64'],validate=True) for k in ('stdout','stderr'))
        assert got['status']==expected.returncode and out==expected.stdout, (got['status'],expected.returncode,err[:100],out[:150],expected.stdout[:150])
        if failure:
            assert failure in err and failure in expected.stderr,(failure,err)
        elif interactive:
            assert err.startswith(b'>>> ') and err==expected.stderr,(err,expected.stderr[:150])
        else:
            assert err==expected.stderr==b'',(err,expected.stderr[:150])
        assert got['v']==1 and not got['mkdirs'] and not got['removes']
        for path,desc in got['writes'].items():
            f=Path(path)
            assert f.parent==root and f.read_bytes()==base64.b64decode(desc['data_b64']) and f.stat().st_mode & 0o777 == desc['mode']
        assert set(got['writes'])=={str(f) for f in root.iterdir() if original.get(str(f),{}).get('data_b64')!=encode(f.read_bytes())}

def main(image):
    rng=random.Random(9321)
    with probe_lease():
        for count in rng.sample(range(2,42),3):
            exercise(image,['-c','import sys, os; print(os.environ["TAG"], sum(i*i for i in range(int(sys.argv[1]))))',str(count)])
        exercise(image,['-'],data=b"def f(n):\n    return n+4\nprint([f(y) for y in range(6) if y%2])\n")
        exercise(image,['-B','main.py','out'],{'main.py':(0o444,b"import sys, fmt\nwith open(sys.argv[1], 'w') as f:\n    f.write(fmt.label(input()))\n"),'fmt.py':(0o400,b"def label(x):\n    return f'[set={x.upper()}]'\n")},b"green\n")
        exercise(image,['-m','task'],{'task.py':(0o500,b"import sys\nprint(__name__,sys.stdin.read().strip())\nsys.exit(7)")},b"hello\n")
        exercise(image,['-c',"open('blocked','w').write('oops')"],{'blocked':(0o444,b"unchanged")},failure=b"PermissionError")
        exercise(image,['-c',"try:\n    1/0\nexcept ZeroDivisionError:\n    print('handled')\nfinally:\n    print('cleanup')"])
        exercise(image,['-c',"import missing_module_for_probe"],failure=b"ModuleNotFoundError")
        for size in (7, 19):
            exercise(image, ['-c', """import numpy as np, sys
a = np.array([[0., 4.], [1., 2.]])
b = np.array([8., 7.])
x = np.linalg.solve(a, b)
v = np.empty(int(sys.argv[1]), dtype=np.float64)
v[:3] = x[0]
v[3:] = x[1]
np.save('samples',v)
print(v.size, v.sum(), x[0], x[1])""",str(size)])
    print('11 Python command differentials passed')

if __name__=='__main__':
    main(Path(sys.argv[1]))
