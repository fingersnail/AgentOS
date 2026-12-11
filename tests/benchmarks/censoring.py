"""D38 ranks incomplete time/throughput observations at their worst attainable value."""
import math
from statistics import median


def worst(metric):
    if metric.endswith(("_per_s", "_hz", "_wakes_s")):
        return 0
    if metric.endswith("_ns") and not metric.startswith(("cost_", "qemu_", "cpu_")) and metric != "cpu_ns":
        return math.inf
    return None


def finite(value):
    return value if value is not None and math.isfinite(value) else None


def center(values):
    return finite(median(values)) if values else None


def paired_ratio(pairs, *, throughput=False):
    # A timed-out numerator over a completed denominator has rank +infinity.
    # Zero achieved throughput in the reference arm gives an unbounded speedup
    # for a positive numerator. Two timeouts provide no ratio.
    values = []
    for variant, reference in pairs:
        if reference > 0 and not (math.isinf(variant) and math.isinf(reference)):
            values.append(variant / reference)
        elif throughput and reference == 0 and variant > 0:
            values.append(math.inf)
    return dict(median_ratio=center(values), ratio_pairs=len(values),
                ratio_unbounded=bool(values and math.isinf(median(values))))
