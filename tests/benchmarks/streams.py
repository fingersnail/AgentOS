"""Compare causal intervals only within one backend and one monotonic clock."""
from .core import Experiment, expect_equal, integer, one, require, sweep
from .linux_host import run_linux


def union(intervals):
    merged = []
    for a, b in sorted(intervals):
        require(a <= b, "interval ends before it begins")
        if merged and a <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(b, merged[-1][1]))
        else:
            merged.append((a, b))
    return merged


def overlap(left, right):
    a, b = union(left), union(right)
    i = j = duration = 0
    while i < len(a) and j < len(b):
        duration += max(0, min(a[i][1], b[j][1]) - max(a[i][0], b[j][0]))
        if a[i][1] <= b[j][1]:
            i += 1
        else:
            j += 1
    return duration


def stream(records, p, seed):
    n, work = p["steps"], p["work"]
    steps = sorted((r for r in records if r["kind"] == "step"), key=lambda r: r["i"])
    require(n >= 4 and [r["i"] for r in steps] == list(range(n)), "incomplete or duplicate ordered steps")
    gen, execute, value = [], [], seed % 65521
    for i, r in enumerate(steps):
        gen_at, ready, begin, end = [integer(r[k], k) for k in ("gen_ns", "ready_ns", "begin_ns", "end_ns")]
        require(gen_at <= ready <= begin <= end and (not execute or execute[-1][1] <= begin),
                f"step {i}: invalid generation or execution order")
        version = 2 if i == n // 2 else 1
        expect_equal((r["version"], r["input"]), (version, value), f"step {i} version and retained state")
        value = (value + work * (seed + i + (3 if version == 2 else 1)) + work*(work-1)//2) % 65521
        expect_equal(r["output"], value, f"step {i} output")
        gen.append((gen_at, ready))
        execute.append((begin, end))
    expect_equal(one(records, "outcome")["result"], value, "final computation")
    miss, edit = one(records, "code-wait"), one(records, "edit")
    missing, resumed = [integer(miss[k], k) for k in ("missing_ns", "resumed_ns")]
    requested, applied = [integer(edit[k], k) for k in ("requested_ns", "applied_ns")]
    require(miss["step"] == 1 and execute[0][1] <= missing <= gen[1][0] <= gen[1][1] <= resumed <= execute[1][0],
            "code miss did not suspend before generating step 1")
    middle = n // 2
    require(edit["step"] == middle and requested <= applied <= execute[middle][0] and execute[middle-1][1] <= applied,
            "edit did not take effect at the target boundary")
    concurrent = overlap(gen, execute)
    gen_total = sum(b-a for a, b in union(gen))
    # Both execution intervals start after translation. Dispatch stays visible
    # separately because it also includes the persistent interpreter's pipe I/O.
    if any("exec_begin_ns" in r for r in steps):
        compile_times, dispatch, body = [], [], []
        for r, (begin, end) in zip(steps, execute):
            compiled, entered, exited = (integer(r[k], k) for k in ("compile_begin_ns", "exec_begin_ns", "exec_end_ns"))
            require(begin <= compiled <= entered <= exited <= end, "Python step outside its dispatch interval")
            compile_times.append(entered - compiled)
            dispatch.append(end - begin)
            body.append((entered, exited))
        execute = body
        concurrent = overlap(gen, execute)
        extra = {"step_compile_ns": compile_times, "step_round_trip_ns": dispatch}
    else:
        extra = {}
    return {**extra, "step_exec_ns": [b-a for a,b in execute], "code_wait_ns": resumed-missing, "generation_ns": gen_total,
            "generation_overlap_ns": concurrent, "generation_overlap_fraction": concurrent / gen_total if gen_total else 0,
            "edit_effect_ns": applied-requested, "workload_ns": integer(steps[-1]["end_ns"], "end_ns")-gen[0][0]}


def experiments():
    points = sweep("steps", [4, 16, 64], work=1024, emit_us=300)
    def guest_stream(records, params, seed):
        timings = stream(records, params, seed)
        timings["fragment_translation_ns"] = [integer(r["translation_ns"], "translation_ns")
                                                for r in sorted((r for r in records if r["kind"] == "step"),
                                                                key=lambda r: r["i"])]
        return timings
    return [Experiment("q3-stream", "bench-q3", points, guest_stream),
            *[Experiment("q3-" + backend, "host", points, stream, host=run_linux, variant=backend,
                         workload="q3-stream") for backend in ("linux-shell", "linux-python")]]
