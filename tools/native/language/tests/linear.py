"""Compare the full least-squares tuple for changed ranks and shapes."""
import base64
import io
import json
from pathlib import Path
import sys
import numpy as np
from differential import exercise
from isolation import probe_lease
from probe import boot


def compare(image, a, b, cutoff):
    expected, residuals, rank, singular = np.linalg.lstsq(a, b, rcond=cutoff)
    src = f"""import numpy as np
a = np.array({a.tolist()})
b = np.array({b.tolist()})
x, r, rank, s = np.linalg.lstsq(a, b, rcond={cutoff!r})
print(rank)
np.save("x", x)
np.save("r", r)
np.save("s", s)
np.save("prediction", np.dot(a, x))
"""
    req = dict(v=1, argv=['python3', '-c', src], cwd='/fit')
    result = json.loads(boot(image, json.dumps(req).encode(), 15))
    assert result['status'] == 0, base64.b64decode(result['stderr_b64'])
    assert result['stderr_b64'] == '' and not result['mkdirs'] and not result['removes']
    assert base64.b64decode(result['stdout_b64']) == f'{rank}\n'.encode()
    writes = result['writes']
    for name, oracle in [('x', expected), ('r', residuals), ('s', singular),
                         ('prediction', a @ expected)]:
        f = writes.pop(f'/fit/{name}.npy')
        assert f['mode'] == 0o644
        actual = np.load(io.BytesIO(base64.b64decode(f['data_b64'])), allow_pickle=False)
        assert actual.shape == oracle.shape and actual.dtype == oracle.dtype
        np.testing.assert_allclose(actual, oracle, rtol=1e-11, atol=1e-12)
    assert not writes


if __name__ == '__main__':
    image = Path(sys.argv[1])
    rng = np.random.default_rng(804)
    with probe_lease():
        for values in (np.array([-3., 1.e-30, 0., 8.75, -0.]),
                       np.asfortranarray(rng.normal(size=(4, 6)), dtype=">f8")):
            buf = io.BytesIO()
            np.save(buf, values)
            exercise(image, ["-c", """import numpy as np
a=np.load("input.npy",allow_pickle=False)
np.savetxt("out.txt",a)
print(a.tolist())
"""], {"input.npy":(0o400,buf.getvalue())})
        for rows, cols in [(7, 3), (3, 6), (6, 6), (9, 5), (4, 7), (13, 9)]:
            a = rng.normal(size=(rows, cols))
            if rows in (4, 9):
                a[-1] = a[0] + 2 * a[1]
                a[:, -1] = -a[:, 0] + a[:, 1]
            compare(image, a, rng.normal(size=rows), None)
        compare(image, np.zeros((4, 3)), np.arange(4.), None)
        compare(image, np.diag([1., 1.e-5, 0.]), np.ones(3), 1.e-4)
        exercise(image, ['-c', """import numpy as linear
a = linear.array([[1.,2.],[2.,4.]])
try:
    linear.linalg.solve(a,linear.ones(2))
except linear.linalg.LinAlgError:
    print(linear.ones_like(a).tolist(),linear.zeros_like(a).tolist())
"""])
    print("11 linear algebra QEMU comparisons passed")
