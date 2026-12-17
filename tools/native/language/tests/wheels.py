"""Offline wheel installs through a guest and through CPython pip."""
import base64
import csv
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from zipfile import ZipFile, ZIP_DEFLATED, ZIP_STORED

from differential import encode
from isolation import probe_lease
from probe import boot


def sample(offset, compression, extra=None, broken=False):
    info = 'example_mod-1.2.dist-info/'
    data = {
        info+'METADATA': b'Metadata-Version: 2.1\nName: example-mod\nVersion: 1.2\n\n',
        info+'WHEEL': b'Wheel-Version: 1.0\nRoot-Is-Purelib: true\nTag: py3-none-any\n',
        'example_mod/__init__.py': f'def add(x): return x+{offset}\n'.encode(),
        **(extra or {})}
    lines = []
    for path, content in data.items():
        digest = base64.urlsafe_b64encode(hashlib.sha256(content).digest()).decode().rstrip('=')
        lines.append(f'{path},sha256={digest},{len(content)}\n')
    data[info+'RECORD'] = (''.join(lines)+info+'RECORD,,\n').encode()
    if broken:
        data['example_mod/__init__.py'] = b'pass\n'
    buf = io.BytesIO()
    with ZipFile(buf,'w',compression) as z:
        for name, content in data.items():
            z.writestr(name,content)
    return buf.getvalue()


def call(image, args, root, files, dirs, env=None):
    req = dict(v=1, argv=args, cwd=root, files=files, dirs=dirs, env=env or {})
    return json.loads(boot(image,json.dumps(req).encode(),15))


def main(image):
    with probe_lease(), tempfile.TemporaryDirectory() as cwd:
        target = Path(cwd)/'modules'
        name = Path(cwd)/'example_mod-1.2-py3-none-any.whl'
        args = ['install','--no-index','--find-links','.', '-q','--no-deps',
                '--no-compile','--target',str(target),'example-mod==1.2']
        dirs = {cwd:0o700}
        for offset, compression in ((17,ZIP_STORED),(-42,ZIP_DEFLATED)):
            target = Path(cwd)/str(offset)
            args[-2] = str(target)
            name.write_bytes(sample(offset,compression))
            files={str(name):dict(mode=0o644,data_b64=encode(name.read_bytes()))}
            oracle = subprocess.run([sys.executable,'-BI','-m','pip',*args],
                env=dict(os.environ, PIP_CONFIG_FILE=os.devnull, PIP_DISABLE_PIP_VERSION_CHECK='1'),
                capture_output=True,cwd=cwd,timeout=30,umask=0o022)
            prefix=['python3','-m','pip'] if offset>0 else ['pip3']
            o=call(image,prefix+args,cwd,files,dirs)
            assert o['status']==oracle.returncode==0,(o['stderr_b64'],oracle.stderr[:180])
            assert base64.b64decode(o['stdout_b64'])==oracle.stdout==b''
            assert base64.b64decode(o['stderr_b64'])==oracle.stderr==b''
            assert set(o['writes'])=={str(p) for p in target.rglob('*') if p.is_file()}
            assert o['mkdirs']=={str(p):p.stat().st_mode&0o777 for p in [target,*target.rglob('*')] if p.is_dir()}
            for path,desc in o['writes'].items():
                p=Path(path)
                assert desc['mode']==p.stat().st_mode&0o777
                payload=base64.b64decode(desc['data_b64'])
                if p.name=='RECORD':
                    assert sorted(csv.reader(payload.decode().splitlines()))==sorted(csv.reader(p.read_text().splitlines()))
                else:
                    assert payload==p.read_bytes()
            script='from example_mod import add; print(add(15))'
            env={'PYTHONPATH':str(target)}
            imported=call(image,['python','-c',script],cwd,o['writes'],{**dirs,**o['mkdirs']},env)
            assert imported['status']==0
            assert base64.b64decode(imported['stdout_b64'])==subprocess.check_output(
                [sys.executable,'-B','-c',script],env=env,cwd=cwd)
        for b, mode, error in [
            (sample(0,ZIP_DEFLATED,broken=True),0o755,b'RECORD'),
            (sample(0,ZIP_STORED,{'../escaped.py':b'pass'}),0o755,b'invalid wheel'),
            (sample(0,ZIP_STORED,{'image.so':b'\x7fELF'}),0o755,b'pure py3'),
            (sample(3,ZIP_DEFLATED),0o555,b'PermissionError')]:
            bad=call(image,['pip',*args],cwd,{str(name):dict(mode=0o644,data_b64=encode(b))},{cwd:mode})
            assert bad['status']==1 and error in base64.b64decode(bad['stderr_b64'])
            assert not bad['writes'] and not bad['mkdirs'] and not bad['removes']
    print('2 wheel installs, 2 imports, 4 guest rejection cases passed')


if __name__=='__main__':
    main(Path(sys.argv[1]))
