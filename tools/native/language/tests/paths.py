"""Compare a supplied tree and signed decimal rounding with Python 3.12."""
import base64
import json
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from differential import exercise
from isolation import probe_lease
from probe import boot


def tree(image, protected):
    src = """from pathlib import Path
import os, shutil
p=Path('src')
for f in sorted(p.rglob('*.txt')):
    if f.is_file():
        dest=Path('out')/f.relative_to(p)
        dest.parent.mkdir(mode=0o750,parents=True,exist_ok=True)
        print(dest, dest.write_text(f.read_text().upper()))
        os.chmod(dest,0o640)
shutil.rmtree(p)
"""
    with TemporaryDirectory() as tmp:
        root=Path(tmp)
        (root/'src/sub').mkdir(parents=True,mode=0o750)
        for name in ['src/sub/a.txt','src/b.txt','src/skip.md','src-new']:
            (root/name).write_text('a–π\n'+name+'\r\n')
        if protected:
            (root/'src/sub/a.txt').chmod(0o000)

        def state():
            return {str(p):(p.stat().st_mode&0o777,
                    None if p.is_dir() else b'' if p.stat().st_mode&0o400==0 else p.read_bytes())
                    for p in root.rglob('*')}

        before=state()
        try:
            r=subprocess.run([sys.executable,'-B','-c',src],cwd=root,umask=0o022,capture_output=True)
            after=state()
        finally:
            if protected:
                (root/'src/sub/a.txt').chmod(0o600)
        req={'v':1,'argv':['python','-c',src],'cwd':str(root),
             'dirs':{p:m for p,(m,b) in before.items() if b is None},
             'files':{p:{'mode':m,'data_b64':base64.b64encode(b).decode()}
                      for p,(m,b) in before.items() if b is not None}}
        guest=json.loads(boot(image,json.dumps(req).encode(),15))
        err=base64.b64decode(guest['stderr_b64'])
        assert guest['status']==r.returncode==int(protected), (err, r.stderr)
        if protected:
            assert b'PermissionError' in err and b'PermissionError' in r.stderr
        else:
            assert err==r.stderr==b''
        assert base64.b64decode(guest['stdout_b64'])==r.stdout
        restored=before.copy()
        restored.update({p:(m,None) for p,m in guest['mkdirs'].items()})
        restored.update({p:(f['mode'],base64.b64decode(f['data_b64']))
                         for p,f in guest['writes'].items()})
        for p in guest['removes']:
            assert not any(str(Path(k).parent)==p for k in restored)
            del restored[p]
        assert restored==after


if __name__=='__main__':
    image=Path(sys.argv[1])
    with probe_lease():
        tree(image,False)
        tree(image,True)
        exercise(image,['-c',"""from decimal import Decimal as D, ROUND_HALF_UP
for i in [-11,-1,0,17,151]:
    x=D(i)/D(8)
    print(x,x.quantize(D('0.01')),x.quantize(D('0.01'),rounding=ROUND_HALF_UP))
print(D(1)/D(13), D('0.30')+D('1.2'), D('12.5')*D('3'))
"""])
        exercise(image,['-c',"""import json
from collections import defaultdict
g=defaultdict(list)
with open('records') as f:
    for line in f:
        row=json.loads(line)
        g[row['k']].append(row)
print(json.dumps(g,separators=(',',':')))
"""],{'records':(0o400,b'{"k":2,"a":3}\n{"k":1,"b":1,"b":2}\n{"k":2,"z":0}\n')})
        exercise(image,['-c',"from pathlib import Path; Path('missing/parent/child').mkdir()"],
                 failure=b'FileNotFoundError')
    print('5 filesystem and decimal differentials passed')
