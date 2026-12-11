from .core import Experiment, expect_equal, integer, one, require, sweep
from .linux_host import run_linux


def environment_ops(records, p, seed):
    rows = sorted((r for r in records if r["kind"] == "env-iteration"), key=lambda r: r["i"])
    require([r["i"] for r in rows] == list(range(p["iterations"])), "missing environment iteration")
    metrics = {op + "_ns": [] for op in ("create", "rebind", "cross_call", "env_miss")}
    seen = set()
    for i, r in enumerate(rows):
        require(r["caller"] and r["callee"] and r["caller"] != r["callee"] and r["caller"] not in seen,
                "expected fresh caller environment and distinct callee")
        seen.add(r["caller"])
        expect_equal((r["before"], r["after"], r["result"]), (seed+i, seed+i+1, seed+i+7),
                     f"iteration {i} bindings and cross-environment result")
        require(r["suspended"] == r["retried"] and r["retried"]["activity"] and r["retried"]["pc"]
                and r["retried"]["args"] == [seed+i], "missing access did not resume with its arguments")
        for op in ("create", "rebind", "cross_call", "env_miss"):
            begin, end = (integer(v, op) for v in r[op])
            require(end >= begin, "negative " + op + " duration")
            metrics[op + "_ns"].append(end-begin)
    return metrics


def mechanisms(records, p, seed):
    rows = [r for r in records if r["kind"] == "mechanism"]
    expect_equal([r["i"] for r in rows], list(range(p["iterations"])), "mechanism iterations")
    expect_equal(one(records, "outcome")["result"], len(rows), "completed mechanism samples")
    metrics = {}
    for op in ("rebind", "fragment", "cross_call"):
        durations = []
        for row in rows:
            begin, end = (integer(x, op) for x in row[op])
            require(end >= begin, "negative " + op + " duration")
            durations.append(end - begin)
        metrics[op + "_ns"] = durations
    return metrics


def recovery(records, p, seed, *, linux=False):
    r = one(records, "recovery")
    causes = {"command": "FileNotFoundError", "dependency": "ModuleNotFoundError", "interface": "KeyError"}
    require(r["failure"] == p["failure"] and r["cause"] == (causes[p["failure"]] if linux else "environment.missing"),
            "incorrect missing resource or reason")
    times = [integer(r[k], k) for k in ("start_ns", "missing_ns", "patched_ns", "resumed_ns", "finished_ns")]
    require(times == sorted(times), "recovery phases out of order")
    expected = [sum((seed+i+j) % 65521 for j in range(p["work"])) % 65521 for i in range(p["blocks"])]
    expect_equal(r["before"], expected, "intermediate block contents before repair")
    expect_equal(r["after"], expected, "intermediate block contents after repair")
    expect_equal(r["result"], sum(expected)+7, "recovered result")
    expect_equal(one(records, "outcome")["result"], r["result"], "reported recovered result")
    old, used = r["original"], r["used"]
    require(len(set(old)) == len(old) == len(set(used)) == len(used) == len(expected)
            and all(isinstance(k, str) and k for k in old+used), "one production identity per block required")
    kept = sum(x == y for x, y in zip(old, used))
    require(kept == (0 if linux else len(old)), f"expected {'fresh' if linux else 'retained'} blocks; retained {kept}")
    phases = {}
    if linux and "interpreter_ready_ns" in r:
        ready, computed = (integer(r[k], k) for k in ("interpreter_ready_ns", "recompute_end_ns"))
        require(times[3] <= ready <= computed <= times[4], "retry phases outside restart interval")
        phases = {"linux_host_interpreter_startup_ns": ready - times[3],
                  "linux_host_recompute_ns": computed - ready, "linux_host_finish_ns": times[4] - computed}
    return {**phases, "workload_ns": times[-1]-times[0], "missing_to_finish_ns": times[-1]-times[1],
            "repair_ns": times[2]-times[1], "resume_ns": times[3]-times[2], "retained_blocks": kept,
            "retained_bytes": 8*kept, "recomputed_blocks": len(old)-kept}


def experiments():
    points = sweep("failure", ["command", "dependency", "interface"], blocks=8, work=1024)
    return [Experiment("q4-mechanisms", "bench-q4", sweep("iterations", [128]), mechanisms),
            Experiment("q4-operations", "bench-q4", sweep("iterations", [16, 128]), environment_ops),
            Experiment("q4-missing", "bench-q4", points, recovery),
            Experiment("q4-linux-retry", "host", points, lambda r,p,s: recovery(r,p,s,linux=True),
                       host=run_linux, variant="linux-retry", workload="q4-missing")]
