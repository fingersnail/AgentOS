"""Recompute the joint decision table from the registered pairs and their receipts."""

from collections import Counter
import csv
import json
from pathlib import Path
from statistics import median

from m8.readings import stats
from .images import save
from .segment import pair_paths

PASS, FAIL, NOISY, MISSING, OBS = "达标", "未达", "受扰无法判定", "缺证", "观察"


def histogram(row, key):
    data = row["bins"].get(key)
    if not data:
        raise ValueError(f"{row['directory']}: missing {key}")
    return Counter(dict(data))


def value(rows, field, statistic):
    hists = [histogram(r, field) for r in rows]
    if statistic == "median":
        return median(stats(h)["p50"] for h in hists)
    pooled = Counter()
    for h in hists:
        pooled.update(h)
    return stats(pooled)[statistic]


def pair_values(rows, gate):
    field, stat = gate["field"], gate["statistic"]
    pairs = {}
    for row in rows:
        v = value([row], field, stat)
        if gate["reference"]:
            v /= value([row], gate["reference"], stat)
        pairs.setdefault(row["pair"], {})[row["arm"]] = v
    return [(p["A"], p["B"]) for p in pairs.values()]


def wins(pairs):
    return dict(
        wins=sum(b < a for a, b in pairs),
        ties=sum(b == a for a, b in pairs),
        losses=sum(b > a for a, b in pairs),
    )


def noninferior(a, b):
    return 10 * b <= 11 * a or b - a <= 1000


def relative(gate, rows):
    a, b = [value([r for r in rows if r["arm"] == arm], gate["field"], gate["statistic"]) for arm in "AB"]
    pairs = pair_values(rows, gate)
    votes = wins(pairs)
    rule = gate["rule"]
    if rule in ("Q487", "Q487-first-four"):
        ok = noninferior(a, b) and votes["losses"] * 2 <= len(pairs)
    elif rule in ("Q332", "Q507"):
        ok = b <= a and votes["wins"] >= votes["losses"]
    else:
        ok = noninferior(a, b)
    return dict(A=a, B=b, pass_bound=ok, within_q284=noninferior(a, b), **votes)


def relative_gate(gate, case, rows, calibration):
    result = relative(gate, rows)
    window_ids = case.get("windows", [list(range(1, case["pairs"] + 1))])
    windows = [relative(gate, subset) for ids in window_ids
               if (subset := [r for r in rows if r["pair"] in ids])]
    result["windows"] = windows
    observed = gate["rule"].startswith("observe-")
    uncertain = not result["pass_bound"] or any(not w["pass_bound"] for w in windows)
    noisy = any(r["host_class"] == "disturbed" for r in rows)
    state = OBS if observed else (PASS if result["pass_bound"] else FAIL)
    if uncertain and noisy:
        state = NOISY
        if len(calibration) == 16 and all(
            r["status"] == "OK" and not r.get("semantics") for r in calibration
        ):
            aa = relative(gate, calibration)
            aa_pairs = pair_values(calibration, gate)
            adverse = [
                (x, y)
                for x, y in pair_values(rows, gate)
                if (y > x if gate["rule"] == "Q332" else not noninferior(x, y))
            ]
            similar = bool(adverse) and max(y - x for x, y in adverse) <= max(y - x for x, y in aa_pairs)
            spread = not aa["pass_bound"] or similar
            result["AA"] = dict(aa, pairs=aa_pairs, comparable_excursion=similar)
            if not spread:
                state = OBS if observed else FAIL
            elif any(w["pass_bound"] for w in windows):
                state = OBS if observed else PASS
                result["limitation"] = "Q295 同 ELF 出现相当波动，保留超界窗，采用登记的通过窗"
    result["state"] = state
    return result


def field_observations(gate, rows, result, initial_bound):
    field = gate["field"]
    pairs = pair_values(rows, gate)
    result["pair_values"] = pairs
    result["pair_stat_maxima"] = {arm: max(pair[i] for pair in pairs) for i, arm in enumerate("AB")}
    result["maxima"] = {arm: max(v for row in rows if row["arm"] == arm
                                 for v, count in row["bins"][field] if count) for arm in "AB"}
    result["disturbed"] = [r.get("directory", r["pair"]) for r in rows if r["host_class"] == "disturbed"]
    if field == "disjoint_ns" and gate["statistic"] == "p99":
        result["initial_bound_ns"] = initial_bound
        result["trials"] = [
            dict(pair=row["pair"], arm=row["arm"], directory=row["directory"],
                 p99_ns=value([row], field, "p99"),
                 above_initial_bound=sum(n for ns, n in row["bins"][field] if ns > initial_bound),
                 host_class=row["host_class"], vcpu_wait_pct=row.get("vcpu_wait_pct"))
            for row in rows
        ]


def current_relative(gate, case, rows, aa, repeat):
    from .review import disposition
    rule, field = gate["rule"], gate["field"]
    if rule == "Q487-first-four":
        rows = [r for r in rows if r["pair"] <= 4]
    primary = relative(gate, rows)
    initial_bound = max(11 * primary["A"] // 10, primary["A"] + 1000)
    field_observations(gate, rows, primary, initial_bound)
    primary["limitations"] = ["最大值及单场归因仅供观察"]
    if rule == "Q507":
        state = NOISY if primary["disturbed"] else (PASS if primary["pass_bound"] else FAIL)
        return dict(primary, state=state)
    observed = rule.startswith("observe-")
    windows = []
    for ids in case.get("windows", []):
        selection = [r for r in rows if r["pair"] in ids]
        if selection:
            windows.append(relative(gate, selection))
    primary["windows"] = windows
    split = rule in ("Q284", "observe-Q284") and any(not w["pass_bound"] for w in windows)
    if primary["pass_bound"] and not split:
        return dict(primary, state=OBS if observed else PASS)
    evidence = case.get("path_counts", {}).get(field, {})
    primary["path_evidence"] = evidence
    if case.get("smoke"):
        return dict(primary, state=OBS if observed else FAIL)
    count = len(case.get("aa_orders", []))
    def complete(seq):
        return 0 < count <= 8 and len(seq) == 2 * count and all(
            r.get("status") == "OK" and not r.get("semantics") for r in seq)
    a = relative(gate, aa) if complete(aa) else None
    b = relative(gate, repeat) if complete(repeat) else None
    for result, records in ((a, aa), (b, repeat)):
        if result:
            field_observations(gate, records, result, initial_bound)
    label, reason = disposition(a, b, called=evidence.get("path"))
    primary.update(review=label, reason=reason, AA=a, independent=b)
    states = {"退化": FAIL, "缺证": MISSING, "待复核": NOISY if primary["disturbed"] else MISSING, "宿主干扰（限制）": OBS}
    return dict(primary, state=OBS if observed and label == "退化" else states[label])


def basic_gate(g, case, rows, aa, repeat=()):
    rule = g["rule"]
    if case.get("protocol") == "T0338" and rule in (
        "Q284", "Q332", "Q487", "Q487-first-four", "Q507", "observe-Q332-Q284", "observe-Q284"):
        return current_relative(g, case, rows, aa, repeat)
    if rule in ("Q284", "Q332", "observe-Q332-Q284", "observe-Q284"):
        return relative_gate(g, case, rows, aa)
    if rule == "Q366":
        from .end_to_end import compare_tasks

        return compare_tasks(rows, case)
    if rule == "gateway-quality":
        from .quality import gateway, current_gateway

        return current_gateway(rows, case.get("clock_rules", {})) if case.get("protocol") == "T0338" else gateway(rows)
    sides = [[r for r in rows if r["arm"] == arm] for arm in "AB"]
    pairs = pair_values(rows, g)
    a, b = [value(rr, g["field"], g["statistic"]) for rr in sides]
    if g["reference"]:
        a, b = [v / value(rr, g["reference"], g["statistic"]) for v, rr in zip((a, b), sides)]
    result = dict(A=a, B=b, **wins(pairs))
    if rule in ("observe-ratio", "observe-median"):
        return dict(result, state=OBS)
    if rule == "each-ratio":
        result["each"] = pairs
        ok = all(v <= g["limit"] for _, v in pairs)
    else:
        ok = b <= g["limit"]
    return dict(result, state=PASS if ok else FAIL)


def evaluate(case, rows, aa, repeat=()):
    noise = {tag: dict(Counter(r["host_class"] for r in seq)) for tag, seq in (("AB", rows), ("AA", aa), ("RC", repeat))}
    report = dict(
        item=case["name"],
        endpoints=case["endpoints"],
        decisions=case["decisions"],
        pairs=case["pairs"],
        samples=case["samples"],
        host=noise,
        gates=[],
        needs_aa=False,
    )
    all_stages = (("AB", rows), ("AA", aa), ("RC", repeat))
    report["excluded_pairs"] = {tag: sorted({r["pair"] for r in seq if r.get("d71_excluded")})
                                for tag, seq in all_stages}
    expected = case["pairs"] - len(report["excluded_pairs"]["AB"])
    rows, aa, repeat = ([r for r in seq if not r.get("d71_excluded")] for _, seq in all_stages)
    missing = [
        r["directory"] + ": " + str(r.get("reason") or r["status"]) for r in rows if r["status"] != "OK"
    ]
    if len(rows) != 2 * expected or not rows:
        missing.append(f"expected {2 * expected} usable receipts, found {len(rows)}")
    bad = [{"directory": r["directory"], "errors": r["semantics"]} for r in rows if r.get("semantics")]
    readings = {}
    for arm in "AB":
        totals = {}
        for row in rows:
            if row["arm"] == arm and row["status"] == "OK":
                for field, bins in row["bins"].items():
                    totals.setdefault(field, Counter()).update(dict(bins))
        readings[arm] = {field: stats(hist) for field, hist in totals.items()}
    report.update(missing=missing, semantic_defects=bad, calibration_receipts=len(aa), readings=readings)
    report["d71_trials"] = [
        dict(directory=row["directory"], pair=row["pair"], arm=row["arm"], stage=tag, classification=row["d71"],
             first=row.get("first_measurement"), excluded=row.get("d71_excluded", False), replacement_pending=row.get("d71_repeat_pending", False))
        for tag, seq in all_stages for row in seq if "d71" in row
    ]
    hard_fail = any(r.get("semantics") and (r["arm"] == "B" or case["name"] in ("region-atomic", "word-call")) for r in rows)
    if case["name"] == "word-call":
        report["word_coverage"] = [
            dict(stage=stage, pair=row["pair"], arm=row["arm"], directory=row["directory"], **row["word_coverage"])
            for stage, records in (("AB", rows), ("AA", aa), ("RC", repeat))
            for row in records if "word_coverage" in row
        ]
    for gate in case["gates"]:
        try:
            detail = {"state": MISSING} if missing else basic_gate(gate, case, rows, aa, repeat)
        except (OSError, ZeroDivisionError, ValueError, KeyError, TypeError, IndexError) as exc:
            detail = {"state": MISSING, "reason": str(exc)}
        report["gates"].append(dict(gate=gate, **detail))
    if case.get("protocol") == "T0338":
        report["review_fields"] = [d["gate"]["field"] for d in report["gates"] if d.get("review") == "待复核"]
    if case["name"] == "gateway128":
        quality = report["gates"][-1]
        for metric in report["gates"][:-1]:
            metric["performance_verified"] = quality.get("performance_verified", False)
    states = {d["state"] for d in report["gates"]}
    report["needs_aa"] = bool(report["review_fields"]) if "review_fields" in report else NOISY in states and not aa
    if hard_fail or FAIL in states:
        result = FAIL
    elif MISSING in states:
        result = MISSING
    elif NOISY in states or any(r.get("d71_repeat_pending") for r in rows):
        result = NOISY
    else:
        result = PASS if PASS in states else OBS
    report["verdict"] = result
    return report


def load_rows(root, case, stage, orders, images):
    from .disturbance import classify, needs_repeat
    out = []
    for i, order in enumerate(orders, 1):
        paths = pair_paths(root / case["name"], stage, i - 1, order)
        complete_pair = all((p / "receipt.json").exists() for p in paths)
        required = complete_pair and needs_repeat(paths)
        replacement = pair_paths(root / case["name"], stage + "D71", i - 1, order)
        use_repeat = required and all((p / "receipt.json").is_file() for p in replacement)
        exclude = use_repeat and needs_repeat(replacement)
        for pos, arm in enumerate(order, 1):
            path = (replacement if use_repeat else paths)[pos - 1]
            relative_path = path.relative_to(root)
            if stage in ("AA", "RC") and not (path / "receipt.json").exists():
                continue
            try:
                if not complete_pair and (path / "receipt.json").exists():
                    raise ValueError("中断未配对")
                row = json.loads((path / "receipt.json").read_bytes())
                row["d71"] = classify(path, row)
                row["host_class"] = row["d71"]["status"]
                row["d71_repeat_pending"] = required and not use_repeat
                row["d71_excluded"] = exclude
                if use_repeat:
                    first = json.loads((paths[pos - 1] / "receipt.json").read_bytes())
                    row["first_measurement"] = dict(directory=first["directory"], bins=first["bins"],
                                                    d71=classify(paths[pos - 1], first))
                if "m8_driver" in case and row.get("m8_driver") != case["m8_driver"]:
                    raise ValueError("M8 host driver differs from the shared registered commit or receiver")
                side = "A" if stage == "AA" else arm
                if (row["arm"], row["source"], row["pair"], row["position"], row["stage"], row["sha256"]) != (
                    arm,
                    side,
                    i,
                    pos,
                    stage + "D71" if use_repeat else stage,
                    images[side][case["image"]].get("sha256"),
                ):
                    raise ValueError("registered arm, position or ELF fingerprint differs")
                if case["name"] == "gateway128" and row["status"] == "OK":
                    row["checks"] = json.loads((path / "checks.json").read_bytes())
                if case["name"] == "region-atomic" and case.get("protocol") == "T0338" and row["status"] == "OK":
                    host = json.loads((path / "guest/trial.json").read_bytes())["host"]
                    row["vcpu_wait_pct"] = host.get("observed", {}).get("vcpu_wait_pct")
            except (OSError, KeyError, ValueError) as exc:
                row = dict(
                    status="MISSING",
                    reason=str(exc),
                    arm=arm,
                    pair=i,
                    directory=str(relative_path),
                    host_class="unknown",
                    bins={},
                )
            out.append(row)
    return out


def absolute_readings(history, primary, results, mode):
    """Compare historical endpoints to matched readings, independently of the decision gates."""
    items = {r["item"]: r for r in results}
    table = []
    for previous in history:
        name, field, statistic = (previous[k] for k in ("case", "field", "statistic"))
        arms = {"A": {}, "B": {}}
        for row in primary[name]:
            if row["status"] == "OK" and row["bins"].get(field):
                arms[row["arm"]][row["pair"]] = row
        matched = sorted(arms["A"].keys() & arms["B"].keys())
        current = dict(previous, mode=mode, registered_pairs=items[name]["pairs"],
                       observed_pairs=len(matched), case_verdict=items[name]["verdict"])
        for arm, readings in arms.items():
            rows = [readings[i] for i in matched]
            current[f"current_{arm}_ns"] = value(rows, field, statistic) if rows else None
        table.append(current)
    return table


def export(root):
    spec = json.loads((root / "registration.json").read_bytes())
    from .review import apply_saved_counts, orders_for_review
    apply_saved_counts(root, spec)
    manifest = root / "preparation/images.json"
    images = json.loads(manifest.read_bytes()) if manifest.is_file() else {}
    primary = {c["name"]: load_rows(root, c, "AB", c["orders"], images) for c in spec["cases"]}
    witnessed = set()
    if any(c["driver"] == "e2e" for c in spec["cases"]):
        from .end_to_end import WITNESSES, checker_timing_hashes
        from q1.grading import timing_digest

        digests = checker_timing_hashes()
        history = json.loads((WITNESSES / "sources.json").read_bytes())
        witnessed.update(arm for arm in "AB" if spec["arms"][arm] == history[arm]["source"])
        for name, observations in primary.items():
            for row in observations:
                if row["status"] != "OK":
                    continue
                if any(g.get("checker_timing", 0) for g in row.get("groups", {}).values()):
                    witnessed.add(row["arm"])
                if name == "gateway128" and row["arm"] not in witnessed:
                    for i, check in enumerate(row["checks"]):
                        path = root / row["directory"] / "guest/grades" / str(i) / "check.json"
                        if not check["first"]["passed"] and path.is_file() and timing_digest(path) in digests:
                            witnessed.add(row["arm"])
                            break
    results = []
    for case in spec["cases"]:
        rows = primary[case["name"]]
        review_orders = orders_for_review(case)
        aa = load_rows(root, case, "AA", review_orders["AA"], images)
        repeat = load_rows(root, case, "RC", review_orders["RC"], images)
        result = evaluate(dict(case, checker_witnesses=sorted(witnessed)), rows, aa, repeat)
        folder = root / case["name"]
        result["interrupted"] = [str(p.relative_to(root)) for p in sorted(folder.glob("interrupted/*/*/receipt.json"))]
        for stage, orders in (("AB", case["orders"]), *review_orders.items()):
            for pair, order in enumerate(orders):
                present = [p / "receipt.json" for p in pair_paths(folder, stage, pair, order) if (p / "receipt.json").exists()]
                if len(present) == 1:
                    result["interrupted"].append(str(present[0].relative_to(root)))
        if not any((p / "receipt.json").is_file()
                   for i, order in enumerate(case["orders"]) for p in pair_paths(folder, "AB", i, order)):
            result["verdict"] = "未运行"
        results.append(result)
    decision = dict(mode=spec["mode"], arms=spec["arms"], results=results)
    if "absolute_history" in spec:
        table = absolute_readings(spec["absolute_history"], primary, results, spec["mode"])
        decision["absolute_values"] = table
        if table:
            with (root / "absolute-values.csv").open("w", newline="") as stream:
                writer = csv.DictWriter(stream, fieldnames=list(table[0]), lineterminator="\n")
                writer.writeheader()
                writer.writerows(table)
    decision["known_limitations"] = [
        dict(case=case["name"], description=case["known_limitation"], observations=result["word_coverage"])
        for case, result in zip(spec["cases"], results) if case.get("known_limitation") and "word_coverage" in result
    ]
    save(root / "decision.json", decision)
    with (root / "decision.csv").open("w", newline="") as stream:
        writer = csv.writer(stream, lineterminator="\n")
        writer.writerow(
            [
                "项目",
                "A 读数",
                "B 读数",
                "门槛及逐项判定",
                "配对胜/平/负",
                "D38",
                "A/A 场数",
                "判定",
                "缺证或语义错误",
            ]
        )
        pack = lambda obj: json.dumps(obj, ensure_ascii=False, separators=(",", ":"))
        for r in results:
            gates = r["gates"]
            sides = [
                {"metrics": [g.get(side) for g in gates], "all_samples": r["readings"][side]} for side in "AB"
            ]
            writer.writerow(
                [
                    r["item"],
                    *map(pack, sides),
                    pack(gates),
                    pack([[g.get(k) for k in ("wins", "ties", "losses")] for g in gates]),
                    pack(r["host"]),
                    r["calibration_receipts"],
                    r["verdict"],
                    pack(r["missing"] + r["semantic_defects"]),
                ]
            )
    if spec["mode"] == "smoke":
        return int(any(r["missing"] or any(g["state"] == MISSING for g in r["gates"]) for r in results))
    return int(any(r["verdict"] not in (PASS, OBS) for r in results))
