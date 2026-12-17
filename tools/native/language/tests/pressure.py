"""Exercise repeated tuple keys, regex and dense arrays on a non-recycling heap."""
import base64
import io
import json
from pathlib import Path
import sys
import numpy as np
from differential import exercise
from isolation import probe_lease
from probe import boot


def arrays(image, length):
    src = """import numpy as np, sys
n=int(sys.argv[1])
a=np.ones(n)
a[n//4:]=2.0
x=(a+3.0)/(4.0*a)
y=np.log(x)
np.save('dense.npy', (x-y)*(x+y))
"""
    req=dict(v=1,argv=['python3','-c',src,str(length)],cwd='/work')
    result=json.loads(boot(image,json.dumps(req).encode(),35))
    assert result['status']==0 and result['stdout_b64']==result['stderr_b64']==''
    assert list(result['writes'])==['/work/dense.npy']
    data=result['writes']['/work/dense.npy']
    assert data['mode']==0o644
    got=np.load(io.BytesIO(base64.b64decode(data['data_b64'])),allow_pickle=False)
    a=np.ones(length)
    a[length//4:]=2.
    x=(a+3.)/(4.*a)
    y=np.log(x)
    np.testing.assert_allclose(got,(x-y)*(x+y),rtol=2e-15,atol=0)


if __name__=='__main__':
    image=Path(sys.argv[1])
    with probe_lease():
        exercise(image,['-c', """import re
seen=set()
for i in range(1200):
    seen.add(((i%3,8),i%9))
    assert re.findall(r'[a-z]+','123abc')==['abc']
    assert ((i%3,8),i%9) in seen
print(len(seen))
"""])
        arrays(image,151037)
    print('2 allocation-sensitive differentials passed')
