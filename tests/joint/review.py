"""Q475/Q483 independent path counts and bounded same-window comparisons."""

import json
import re
from pathlib import Path

from benchmarks.artifacts import digest_file


def read_counts(path, arms, cases):
    if path is None:
        return {}
    known = {c["name"]: {g["field"] for g in c["gates"]} for c in cases}
    counts = {}
    for item in json.loads(path.read_bytes()):
        case, field = item["case"], item["field"]
        if field not in known.get(case, set()) or field in counts.get(case, {}):
            raise ValueError(f"unknown or duplicate counted field {case}/{field}")
        records = {}
        for arm in "AB":
            raw = (path.parent / item[arm]).resolve()
            row = json.loads(raw.read_bytes())
            if (
                row["revision"] != arms[arm]
                or (row["case"], row["field"]) != (case, field)
                or row["whole_endpoint"] is not True
                or row["lost"] != 0
                or type(row["calls"]) is not int
                or row["calls"] < 0
                or not row["counter"]
                or not re.fullmatch(r"[0-9a-f]{64}", row["diagnostic_elf_sha256"])
            ):
                raise ValueError(f"{raw}: incomplete independent window count")
            records[arm] = dict(row, receipt_sha256=digest_file(raw))
        if records["A"]["counter"] != records["B"]["counter"]:
            raise ValueError("independent images counted different paths")
        called = any(r["calls"] for r in records.values())
        sites = item.get("changed_sites", [])
        if not called:
            if not isinstance(sites, list) or not sites or not all(isinstance(s, str) and s for s in sites):
                raise ValueError(f"{case}/{field}: zero attribution needs the changed functions or branches")
            for arm, row in records.items():
                hits = row.get("site_calls", {})
                if not isinstance(hits, dict) or any(type(hits.get(s)) is not int or hits[s] != 0 for s in sites):
                    raise ValueError(f"{case}/{field}/{arm}: missing zero count for a changed site")
        counts.setdefault(case, {})[field] = dict(
            path="called" if called else "zero", counts=records, changed_sites=sites
        )
    return counts


def disposition(aa, independent, *, called):
    if called == "called":
        return "退化", "计数证实改动路径有调用"
    if called != "zero":
        return "缺证", "需要两份独立计数镜像的端点收据"
    if aa is None or independent is None:
        return "待复核", "登记同窗同 ELF A/A 与独立 AB/BA"
    independent_gap = independent["B"] - independent["A"]
    same_elf_gap = max(abs(b - a) for a, b in aa["pair_values"])
    comparable = same_elf_gap >= independent_gap > 0
    aa.update(max_pair_gap_ns=same_elf_gap, independent_gap_ns=independent_gap,
              comparable_excursion=comparable)
    if (
        comparable
        or not aa["within_q284"]
        or independent["pass_bound"]
        or independent["losses"] <= independent["wins"]
    ):
        return "宿主干扰（限制）", "同 ELF 有同量级异常，或独立配对未稳定变慢"
    return "退化", "独立配对持续超界且同 ELF 自比不能解释"


def orders_for_review(case):
    orders = case.get("aa_orders", [])
    return {"AA": orders, "RC": ["BA" if order == "AB" else "AB" for order in orders]}


def apply_saved_counts(root, spec):
    path = root / "independent-counts.json"
    if path.is_file():
        saved = json.loads(path.read_bytes())
        for case in spec["cases"]:
            case.setdefault("path_counts", {}).update(saved.get(case["name"], {}))
