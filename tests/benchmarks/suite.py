from .core import Experiment, integer, one, require, sweep
from . import ablation, coordination, cpu_scaling, environments, model, streams


def overhead(records, params, seed):
    n = params["iterations"]
    r = one(records, "overhead")
    expected = n * (n - 1) // 2
    require(r["off_checksum"] == r["on_checksum"] == expected and r["emitted"] == n,
            "expected identical loop results and one measurement per enabled iteration")
    off, on = (integer(r[k], k) for k in ("off_ns", "on_ns"))
    return {"recording_off_ns": off, "recording_on_ns": on, "instrumentation_ns_per_record": (on - off) / n}


def experiments():
    base = [Experiment("overhead", "bench-overhead", sweep("iterations", [1000, 10000]), overhead),
            *coordination.experiments(), cpu_scaling.experiment(), *streams.experiments(), model.experiment(), *environments.experiments()]
    return [*base, *ablation.variants(base)]
