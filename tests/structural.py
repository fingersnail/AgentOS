"""Run the D49 kernel comparison in adjacent, alternating boots on one host."""
import argparse
import csv
import os
import statistics
import time
from pathlib import Path

from benchmarks.core import ROOT
from q1.metrics import read
from q1_trace import write
from benchmarks.paired import alternating_pair
from structural_sources import observe
from benchmarks.artifacts import digest_file
from benchmarks.host_state import host_sample

GOALS = Path(__file__).with_name("structural-goals.json")


def schedule(groups, smoke, round_index=0):
    for index, group in enumerate(groups):
        sides = alternating_pair(index + round_index)
        if group.startswith("wake") and not smoke:
            sides = ("current", "baseline", "current", "baseline", "current")
        if group == "session1":
            sides = sides * 4  # each side has one warmup followed by 3 × 19 measured steps
        for slot, side in enumerate(sides, 1):
            yield group, slot, side


def evaluate(goals, trials, smoke):
    readings, results = {}, []
    for key, metric in goals.items():
        samples = [r for r in trials if r["group"] == metric["group"] and not r.get("warmup")]
        values = {}
        for side in ("current", "baseline"):
            sequence = [r["values"].get(key) for r in samples if r["side"] == side]
            if key == "step_1":
                steps = [r.get("step_samples_ms",[]) for r in samples if r["side"]==side]
                if len(steps)==3 and all(len(s)==19 for s in steps):
                    values[side] = statistics.median(x for s in steps for x in s)
            elif sequence and all(isinstance(v,(int,float)) and v >= 0 for v in sequence):
                values[side] = (max if side == "baseline" and metric["rule"] == "baseline_max"
                                else statistics.median)(sequence)
        readings[key] = values
    for key, metric in goals.items():
        samples = [r for r in trials if r["group"] == metric["group"] and not r.get("warmup")]
        values = readings[key]
        rule = metric["rule"]
        limit = metric.get("limit")
        target = {"report":"只报告", "baseline_max":"≤ 同时段对照两场最大值",
                  "le":f"≤ {limit}", "lt":f"< {limit}",
                  "baseline_ratio":f"≤ 对照 × {limit}",
                  "current_ratio":f"≤ 本内核 {metric.get('relative')} × {limit}"}[rule]
        if rule in ("baseline_max","baseline_ratio"):
            limit = values["baseline"] * limit if "baseline" in values else None
        if rule == "current_ratio":
            ref = readings.get(metric["relative"],{}).get("current")
            limit = ref * limit if ref is not None else None
        why = list(dict.fromkeys(
            detail for r in samples for detail in [r.get("errors",{}).get(key) or
                (r.get("error") if key not in r["values"] else None)] if detail))
        missing = len(values) != 2 or rule != "report" and limit is None
        invalid = any(key in r.get("invalid", ()) for r in samples if r["side"] == "current")
        if rule in ("baseline_max","baseline_ratio") and any(key in r.get("invalid", ()) for r in samples if r["side"] == "baseline"):
            missing = True
        if rule == "current_ratio" and any(metric["relative"] in r.get("invalid", ()) for r in trials if r["side"] == "current"):
            missing = True
        if invalid:
            verdict = "FAIL"
        elif missing:
            verdict = "PENDING"
        elif rule == "report":
            verdict = "只报告"
        elif smoke and any(r["reduced"] for r in samples):
            verdict = "冒烟读数"
        else:
            passed = values["current"] < limit if rule == "lt" else values["current"] <= limit
            verdict = "PASS" if passed else "FAIL"
        results.append(dict(id=key, metric=metric["label"], unit=metric["unit"], goal=target,
                            **{s:values.get(s) for s in ("current","baseline")}, threshold=limit,
                            status=verdict, reason=" / ".join(why),
                            sources=[r["source"] for r in samples]))
    return results


def export(folder, data):
    rows = data["metrics"]
    write(folder/"structural.json", data)
    with (folder/"structural.csv").open("w", newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=list(rows[0]))
        writer.writeheader()
        for r in rows:
            writer.writerow({**r, "sources":" | ".join(r["sources"])})
    lines = ["## 结构性验收（D49、Q050）", "", "规模为" + ("冒烟。" if data["smoke"] else "正式。"),
             "", "| 指标 | 目标 | 当前 | 对照 | 判定 | 原始目录 |", "|---|---|---:|---:|---|---|"]
    for r in rows:
        def show(side):
            return "—" if r[side] is None else f"{r[side]:,.6g}"
        links = " ".join(f"[{i}]({s}/receipt.json)" for i,s in enumerate(r["sources"],1))
        lines.append(f"| {r['metric']}（{r['unit']}） | {r['goal']} | {show('current')} | {show('baseline')} | {r['status']} | {links} |")
    for r in rows:
        if r["reason"]:
            lines.extend(("", f"- {r['metric']}　{r['reason']}"))
    (folder/"STRUCTURAL.md").write_text("\n".join(lines)+"\n")


def main(argv):
    p = argparse.ArgumentParser(prog="bench.py structural", description=__doc__)
    p.add_argument("--kernel", type=Path, default=os.getenv("AGENT_OS_KERNEL", ROOT/"target/x86_64-unknown-none/release/agent-kernel"))
    p.add_argument("--baseline-kernel", type=Path, default=os.getenv("STRUCTURAL_BASELINE_KERNEL"))
    p.add_argument("--wake-baseline", type=Path, default=os.getenv("STRUCTURAL_WAKE_KERNEL"))
    p.add_argument("--session-baseline", type=Path, default=os.getenv("STRUCTURAL_SESSION_KERNEL"))
    p.add_argument("--group", action="append", help="只采集指定组，可以重复指定")
    p.add_argument("--source", type=Path, default=os.getenv("published"))
    p.add_argument("--smoke", action="store_true")
    p.add_argument("--out", type=Path, default=ROOT/"tests/results/structural")
    a = p.parse_args(argv)
    settings = read(GOALS)
    folder = a.out.resolve()
    folder.mkdir(parents=True, exist_ok=True)
    if any(folder.glob("*/receipt.json")) or (folder/"structural.json").exists():
        p.error("结果目录已有结构性试次，请指定新的 --out")
    baseline = a.baseline_kernel
    wake = a.wake_baseline or baseline
    session = a.session_baseline or baseline
    groups = list(dict.fromkeys(m["group"] for m in settings["metrics"].values()))
    if a.group and set(a.group)-set(groups):
        p.error("未知采集组；可选 " + ", ".join(groups))
    groups = [g for g in groups if not a.group or g in a.group]
    trials = []
    data = dict(schema=1, smoke=a.smoke, goals=settings, trials=trials)
    hashes = {}
    for group, slot, side in schedule(groups, a.smoke):
        kernel = a.kernel if side == "current" else wake if group.startswith("wake") else session if group.startswith("session") else baseline
        loc = f"{group}-{slot}-{side}"
        path = folder/loc
        path.mkdir()
        sample = dict(group=group, side=side, source=loc, values={}, errors={}, invalid=[], commands=[],
                      warmup=group=="session1" and slot<=2,
                      reduced=a.smoke and group not in ("dispatch","unmap","uart","session1","session16"),
                      started=time.time(), host_before=host_sample())
        trials.append(sample)
        print(loc, flush=True)
        try:
            if not kernel or not kernel.is_file():
                raise ValueError(f"缺少 {side} ELF，请指定 --kernel、--baseline-kernel 或 --wake-baseline")
            kernel = kernel.resolve()
            if kernel not in hashes:
                hashes[kernel] = digest_file(kernel)
            sample.update(kernel=str(kernel), sha256=hashes[kernel])
            if group.startswith("wake") and side == "baseline" and hashes[kernel] != settings["wake_reference_sha256"]:
                raise ValueError("唤醒对照 ELF 与 T0149 发布 SHA-256 不符")
            if group.startswith("session") and side == "baseline" and hashes[kernel] != settings["session_reference_sha256"]:
                raise ValueError("会话对照 ELF 与 T0162 发布 SHA-256 不符")
            observe(group, path, kernel, a, sample)
        except (AssertionError, KeyError, IndexError, TypeError, ValueError, OSError, RuntimeError) as exc:
            sample["error"] = str(exc) or type(exc).__name__
        finally:
            sample.update(ended=time.time(),host_after=host_sample())
            write(path/"receipt.json",sample)
    goals = {k:m for k,m in settings["metrics"].items() if m["group"] in groups}
    data["metrics"] = evaluate(goals,trials,a.smoke)
    export(folder,data)
    print(folder/"STRUCTURAL.md")
    return int(any(r["status"] in ("FAIL","PENDING") for r in data["metrics"]))
