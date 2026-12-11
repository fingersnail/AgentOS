"""Wall budgets from recorded D37 scale points. No workload is launched."""
import csv
from pathlib import Path

PERFORMANCE = Path(__file__).resolve().parents[1] / "reports/m7-formal/1-performance.csv"


def compressed_seconds(wall, factor, window=900):
    arrival = min(window,wall)
    return wall-arrival+arrival/factor


def trace_budgets(sizes, runs, factor=1, table=PERFORMANCE):
    by_size = {}
    if table.is_file():
        with table.open(newline="") as stream:
            for row in csv.DictReader(stream):
                if (row["load"] == "trace" and row["system"] == "guest" and row["condition"].startswith("formal kernel=")
                        and row["metric"] == "wall_ns" and row["statistic"] == "median" and row["status"] == "MEASURED"):
                    by_size[int(row["size"])] = float(row["value"]) / 1e9
    return [(size, runs * compressed_seconds(by_size[size],factor) if size in by_size else None) for size in sizes]


def print_budget(sizes, repeat, warmup, variants, factor):
    runs = (repeat + warmup) * len(variants)
    estimate = trace_budgets(sizes, runs, factor)
    source = str(PERFORMANCE)
    print(f"每档 {repeat} 次正式 + {warmup} 次预热，变体 {', '.join(variants)}。")
    if factor != 1:
        print(f"合成到达压缩 ×{factor:g}，按压缩后的十五分钟到达窗和实测拖尾估时。")
    total, unknown = 0, 0
    for size, seconds in estimate:
        if seconds is None:
            unknown += 1
        else:
            total += seconds
        duration = "未知" if seconds is None else f"{seconds:.1f} s"
        print(f"{size} 个身份 × {runs} 次，预计 {duration}（D37 同规模完整系统中位数，{source}）")
    print(f"预计总耗时 {total:.1f} s" + (f" 加 {unknown} 档未知" if unknown else ""))
