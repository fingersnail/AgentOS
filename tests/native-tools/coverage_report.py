#!/usr/bin/env python3
"""Reopen paired evidence. Include unattempted bundles in coverage denominators."""
import argparse
from collections import Counter, defaultdict
import json
from pathlib import Path
from statistics import median

from cases import require
from evidence import CATEGORIES, failure_route, read, review_pair
from receipts import require_group, retry_free


def matrix(items, directories, widths, delays, *, repeat=1, pins=None):
    by_line = {b["line"]: b for b in items}
    requested = {(line, w, d) for line in by_line for w in widths for d in delays}
    require(requested and len(requested) == len(items)*len(widths)*len(delays), "empty or duplicate population")
    samples = defaultdict(list)
    lanes = Counter({k: 0 for k in CATEGORIES})
    seen, passed = set(), set()
    comparison = dict(legacy_points=0, byte_equal=0, byte_different=0, command_output_different=0)
    unverified = 0
    for position, directory in enumerate(directories):
        require(not directory.is_symlink(), "reused report directory")
        report = read(directory / "report.json")
        retry_free(report)
        if pins:
            require(report["line"] == items[position]["line"], "report line mismatch")
        require(report.get("repeat", 1) == repeat, "retry substituted as a registered repetition")
        line = report["line"]
        bundle = by_line[line]
        folders = sorted(directory.glob("w*-*/settings.json"))
        require(len(folders) == report["requested"] == len(report["completed"]) + len(report["failures"]),
                "unfinished report")
        expected = [f"w{r['width']}-{r['delay']}" for r in report["completed"]] + report["failures"]
        require(sorted(expected) == sorted(p.parent.name for p in folders), "missing or duplicated report stage")
        for folder in folders:
            root = folder.parent
            config = read(folder)
            retry_free(config)
            width, delay = config["width"], config["delay"]
            key = (line, width, delay)
            require(key in requested and key not in seen and root.name == f"w{width}-{delay}", "wrong or repeated point")
            seen.add(key)
            require(config["bundle_sha256"] == bundle["bundle_sha256"] and
                    config["script_sha256"] == bundle["script_sha256"] and config["seed"] == 17,
                    "registration changed")
            require(config.get("repeat", 1) == repeat, "wrong repeat")
            if "plans" in bundle:
                require(config["plans"] == bundle["plans"] and config["script_blob"] == bundle["script_blob"],
                        "wrong adapter or substituted operations")
            if pins:
                require(all(config[k] == value for k, value in pins.items())
                        and config.get("checker_image_sha256") == pins.get("checker_image_sha256"),
                        "image or memory changed")
                require(not (root.parent/(root.name+".failure")).exists() or root.name in report["failures"],
                        "failed stage silently replaced")
            if root.name in report["failures"]:
                require_group(config)
                lanes[failure_route(root / "native")] += width
                continue
            pair = review_pair(root, config, dict(rounds=bundle["turns"]))
            require(any(all(row[k] == v for k, v in pair.items()) and row["width"] == width
                        and row["delay"] == delay for row in report["completed"]), "changed measurement")
            lanes.update(pair["native"]["lanes"])
            comparison["legacy_points"] += int(pair["legacy_match"])
            for field in ("byte_equal", "byte_different", "command_output_different"):
                comparison[field] += pair[field]
            unverified += pair["native"]["unverified_dispatch_lanes"]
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
                                         enclosing_matches=matched, execution_credit=0)
    metrics = [dict(width=w, delay=d, memory_mib=m, group=g, arm=a, route=r,
                    **{k: stats([row[k] for row in values]) for k in ("cpu_ns", "peak_rss_bytes", "wall_ns")})
               for (w, d, m, g, a, r), values in sorted(samples.items())]
    return dict(bundles=len(items), points=len(requested), attempted=len(seen), matched=len(passed),
                unverified_dispatch_lanes=unverified, comparison="original-first-v1", **comparison,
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
    result.update(scope="diagnostic delivery comparison", tool_execution="unverified")
    args.out.touch(mode=0o600, exist_ok=False)
    args.out.write_text(json.dumps(result, indent=2))
    print(result["matched"], "/", result["points"], "matched")
    raise SystemExit(int(result["matched"] != result["points"]))
