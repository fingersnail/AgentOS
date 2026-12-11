"""Two real Linux execution loops for the same incremental arithmetic program."""
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from time import monotonic_ns as now, sleep


def kernel():
    namespace = {}
    for line in sys.stdin:
        request = json.loads(line)
        compile_begin = now()
        code = compile(request["source"], "<generated step>", "exec")
        exec_begin = now()
        exec(code, namespace)
        exec_end = now()
        print(json.dumps(dict(value=namespace["value"], compile_begin_ns=compile_begin,
                              exec_begin_ns=exec_begin, exec_end_ns=exec_end)), flush=True)


def run(backend, p, seed, directory):
    n, work = p["steps"], p["work"]
    middle = n // 2
    def source(i, version):
        add = seed + i + (3 if version == 2 else 1)
        if backend == "linux-shell":
            return (f'v=$1\nj=0\nwhile [ "$j" -lt {work} ]; do\n'
                    f'  v=$(( (v + {add} + j) % 65521 ))\n  j=$((j + 1))\ndone\nprintf "%s\\n" "$v"\n')
        init = f"value={seed % 65521}\n" if i == 0 else ""
        return init + f"for j in range({work}):\n    value=(value+{add}+j)%65521\n"

    def generate(i):
        start = now()
        sleep(p["emit_us"] / 1e6)
        path = directory / f"step-{i}"
        def write(version):
            code = source(i, version)
            if backend == "linux-shell":
                path.write_text(code)
            return code
        code, requested, version = write(1), None, 1
        if i == middle:
            requested = now()
            version = 2
            code = write(version)
        return {"kind": "step", "i": i, "version": version, "gen_ns": start, "ready_ns": now()}, code, path, requested

    worker = None
    if backend == "linux-python":
        worker = subprocess.Popen([sys.executable, "-u", "-B", __file__, "kernel"], stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE, text=True)
    rows, value = [], seed % 65521
    try:
        with ThreadPoolExecutor(max_workers=1) as pool:
            future = pool.submit(generate, 0)
            for i in range(n):
                row, code, path, requested = future.result()
                row.update(input=value, begin_ns=now())
                if i == 1:
                    rows.append({"kind": "code-wait", "step": i, "missing_ns": missing, "resumed_ns": row["begin_ns"]})
                if requested is not None:
                    rows.append({"kind": "edit", "step": i, "requested_ns": requested, "applied_ns": row["begin_ns"]})
                if 0 < i < n - 1:
                    future = pool.submit(generate, i + 1)
                if worker is None:
                    value = int(subprocess.check_output(["/bin/sh", path, str(value)], text=True))
                else:
                    worker.stdin.write(json.dumps({"source": code}) + "\n")
                    worker.stdin.flush()
                    response = json.loads(worker.stdout.readline())
                    value = response.pop("value")
                    row.update(response)
                row.update(output=value, end_ns=now())
                rows.append(row)
                if i == 0:
                    missing = row["end_ns"]
                    future = pool.submit(generate, 1)
        rows.append({"kind": "outcome", "result": value, "reply": "", "input_tokens": 0, "output_tokens": 0})
        return rows
    finally:
        if worker:
            worker.stdin.close()
            worker.wait()
            worker.stdout.close()


if __name__ == "__main__":
    if sys.argv[1] == "kernel":
        kernel()
    else:
        spec = json.load(sys.stdin)
        with tempfile.TemporaryDirectory(prefix="m5-steps-") as d:
            print(json.dumps(run(sys.argv[1], spec["params"], spec["seed"], Path(d))))
