#!/usr/bin/env python3
"""Reopen paired evidence. Include unattempted bundles in coverage denominators."""
import argparse
from collections import Counter, defaultdict
import json
from pathlib import Path
from statistics import median

from cases import require
from evidence import CATEGORIES, compare, failure_route, read, review


def matrix(items, directories, widths, delays):
    by_line = {b["line"]: b for b in items}
    requested = {(line, w, d) for line in by_line for w in widths for d in delays}
    require(requested and len(by_line) == len(items), "empty or duplicate population")
    samples = defaultdict(list)
    lanes = Counter({k: 0 for k in CATEGORIES})
    seen, passed = set(), set()
    for directory in directories:
        report = read(directory / "report.json")
        line = report["line"]
        bundle = by_line[line]
        folders = sorted(directory.glob("w*-*/settings.json"))
        require(len(folders) == report["requested"] == len(report["completed"]) + len(report["failures"]),
                "unfinished report")
        for folder in folders:
            root = folder.parent
            config = read(folder)
            width, delay = config["width"], config["delay"]
            key = (line, width, delay)
            require(key in requested and key not in seen and root.name == f"w{width}-{delay}", "wrong or repeated point")
            seen.add(key)
            require(config["bundle_sha256"] == bundle["bundle_sha256"] and
                    config["script_sha256"] == bundle["script_sha256"] and config["seed"] == 17,
                    "registration changed")
            if root.name in report["failures"]:
                lanes[failure_route(root / "native")] += width
                continue
            pair = compare(review(root / "original", False, config), review(root / "native", True, config),
                           dict(rounds=bundle["turns"]))
            require(any(all(row[k] == v for k, v in pair.items()) and row["width"] == width
                        and row["delay"] == delay for row in report["completed"]), "changed measurement")
            lanes.update(pair["native"]["lanes"])
            passed.add(key)
            for arm in ("original", "native"):
                measurement = pair[arm]
                for route, count in measurement["lanes"].items():
                    if count:
                        require(count == width, "different execution routes across lanes")
                        samples[width, delay, config["memory_mib"], config["group"], arm, route].append(measurement)

    def stats(values):
        return dict(raw=values, median=median(values), minimum=min(values), maximum=max(values))

    families = defaultdict(Counter)
    for line, b in by_line.items():
        matched = sum((line, w, d) in passed for w in widths for d in delays)
        for turn in b["turns"]:
            for op in turn["operations"]:
                for dep in op["dependencies"]:
                    key = (dep["tool"], tuple(dep["family"]), tuple(dep["via"]), op["route"])
                    families[key].update(registered=1, requested=len(widths)*len(delays),
                                         enclosing_matches=matched if dep["status"] != "unknown" else 0)
    metrics = [dict(width=w, delay=d, memory_mib=m, group=g, arm=a, route=r,
                    **{k: stats([row[k] for row in values]) for k in ("cpu_ns", "peak_rss_bytes", "wall_ns")})
               for (w, d, m, g, a, r), values in sorted(samples.items())]
    return dict(bundles=len(items), points=len(requested), attempted=len(seen), matched=len(passed),
                coverage=len(passed)/len(requested), lanes=lanes, unattempted_lanes=sum(w for _, w, _ in requested-seen),
                metrics=metrics, families=[dict(tool=t, family=f, via=v, route=r, **counts)
                                           for (t, f, v, r), counts in sorted(families.items())])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("inventory", type=Path)
    parser.add_argument("reports", type=Path, nargs="*")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--delay", action="append", choices=("none", "uniform", "recorded"))
    args = parser.parse_args()
    result = matrix(read(args.inventory)["bundles"], args.reports, (1, 16, 128),
                    args.delay or ("none", "uniform", "recorded"))
    args.out.touch(mode=0o600, exist_ok=False)
    args.out.write_text(json.dumps(result, indent=2))
    print(result["matched"], "/", result["points"], "matched")
    raise SystemExit(int(result["matched"] != result["points"]))
