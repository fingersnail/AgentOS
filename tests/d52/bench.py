"""D52/D53 paired guest probes. Every duration and counter comes from the selected ELF's trial."""
import argparse
from collections import defaultdict
import json
from pathlib import Path
import re
import time

from benchmarks.core import ROOT
from q1_trace import write
from structural import schedule
from structural_sources import quantile, run
from benchmarks.artifacts import digest_file
from benchmarks.host_state import host_sample

FIELDS = json.loads(Path(__file__).with_name("metrics.json").read_bytes())
D53 = json.loads((Path(__file__).parents[1] / "d53/cases.json").read_bytes())
READING = re.compile(r"(d52 value|d53 value|reading) ([a-zA-Z0-9_]+) (\d+)$")
COUNTERS_MISSING = "前提未满足，组件读数缺项"
PENDING = "前提未满足"
IDLE_BASELINE_SHA256 = "a9c18e7055a2da82b013bbf6661beb44d50607e55cad5a341d57045760849ff2"


def trial_result(name, case, *, series="d52", trial=None):
    if trial is None:
        trial, = case["trials"]
    expected = FIELDS[name] if series == "d52" else D53[name]["metrics"]
    prefixes = ("d52 value", "reading") if series == "d52" else ("d53 value",)
    fields = defaultdict(list)
    indexed = defaultdict(dict)
    witness = {}
    unevaluated = []
    for event, count in trial["events"].items():
        _, kind, message = event.split(" | ", 2)
        if kind == "checked":
            m = READING.fullmatch(message)
            if m and m[1] in prefixes:
                fields[m[2]].extend([int(m[3])] * count)
            elif series == "d53" and message.startswith("d53 sample "):
                _, _, key, ordinal, value = message.split()
                position = int(ordinal)
                if count != 1 or position in indexed[key]:
                    raise ValueError(f"{name}: duplicate {key} sample {position}")
                indexed[key][position] = int(value)
            elif message.startswith((series + " ", "reading ")) or message.endswith(": ok"):
                witness[message] = count
    failure = trial.get("failure", "")
    status = case["status"]
    completed = status == "PASS" or status == "SKIP" and COUNTERS_MISSING in failure
    semantic = "PASS" if completed else "FAIL" if status == "FAIL" else PENDING
    missing = [key for key in expected if not fields.get(key)]
    if series == "d53":
        spec = D53[name]
        for key, positions in indexed.items():
            order = sorted(positions)
            samples = [positions[i] for i in order]
            if order != list(range(1, len(samples) + 1)) or sorted(samples) != sorted(fields[key]):
                raise ValueError(f"{name}: inconsistent indexed readings for {key}")
            fields[key] = samples
        if name in ("net-block", "net-block-loss"):
            for key in ("retransmissions", "net_dropped"):
                if fields.get(key):
                    fields[key + "_total"] = [sum(fields[key])]
        for key in ("plan_hits", "binding_frame_hits"):
            hits = fields.get(key)
            if hits:
                if any(hit not in (0, 1) for hit in hits):
                    raise ValueError(f"{name}: expected 0/1 per {key} lookup")
                fields[key.removesuffix("_hits") + "_hit_ppm"] = [1_000_000 * sum(hits) // len(hits)]
        for numerator, denominator, ratio in (
            ("acks", "data_segments", "acks_per_segment_ppm"),
            ("ipi_observers", "wake_ipis", "observers_per_ipi_ppm"),
        ):
            total = sum(fields.get(denominator, []))
            if total and fields.get(numerator):
                fields[ratio] = [1_000_000 * sum(fields[numerator]) // total]
        missing = [key for key in expected if len(fields[key]) < spec.get("samples", {}).get(key, 1)]
        for key, count in spec.get("exactSamples", {}).items():
            if len(fields[key]) != count and key not in missing:
                missing.append(key)
        missing.extend(key + ">0" for key in spec.get("positive", []) if fields[key] and not any(fields[key]))
        if any(key.startswith("d53 capture-lost ") for key in witness):
            missing.append("capture-lost")
        if name == "gateway-delivery-peer" and (not any(fields["other_session_advances"]) or "capture-lost" in missing):
            unevaluated.append("artifact_verify_block_ns")
        if completed and not any(key.startswith("d53 checked ") for key in witness):
            semantic = PENDING
    elif name.startswith("wake-"):
        if status == "SKIP" and fields.get("resumed") == [12, 12]:
            semantic = "PASS"
            if "ready_carrier_entry" in failure or "timestamps" in failure:
                missing.append("ready_carrier_entry")
            if "HLT timeline" in failure:
                missing.append("HLT timeline")
        for load in ("idle", "busy"):
            key = f"host_{load}_ns"
            if len(fields.get(key, [])) != len(fields.get(f"ready_{load}_ns", [])) and key not in missing:
                missing.append(key)
    if name == "file-tools":
        per_tool = {"file_read_processes": 5, "file_write_processes": 2, "file_edit_processes": 3}
        for key in expected:
            n = per_tool.get(key, 10)
            if len(fields.get(key, [])) != n and key not in missing:
                missing.append(key)
    if name == "fault-race" and not any(fields.get("spurious_resumed", [])):
        witness["已映射页缺页后继续执行"] = PENDING
        if semantic == "PASS":
            semantic = PENDING
        if "spurious_resumed" not in missing:
            missing.append("spurious_resumed")
    return dict(semantic=semantic, measurements=PENDING if missing else "完整" if expected else "无计数项",
                missing=missing, observations=dict(fields), witness=witness, reason=failure, seed=trial["seed"],
                boots=trial["boots"], seconds=trial["seconds"], **({"unevaluated": unevaluated} if unevaluated else {}))


def summary(trials, compare_idle=False):
    result = {}
    for name in dict.fromkeys(t["case"] for t in trials):
        rows = [t for t in trials if t["case"] == name]
        sides = {}
        verdicts = {}
        for side in dict.fromkeys(r["side"] for r in rows):
            batch = [r for r in rows if r["side"] == side]
            verdict = {r["semantic"] for r in batch}
            verdicts[side] = "FAIL" if "FAIL" in verdict else PENDING if PENDING in verdict else "PASS"
            samples = defaultdict(list)
            for r in batch:
                for key, ns in r["observations"].items():
                    if key not in r.get("unevaluated", []):
                        samples[key].extend(ns)
            sides[side] = {key:dict(n=len(v), p50=quantile(v,.50), p99=quantile(v)) for key,v in sorted(samples.items()) if v}
        ratios = {}
        for key, current in sides.get("current", {}).items():
            if ref := sides.get("baseline", {}).get(key):
                ratios[key] = {p:current[p]/ref[p] if ref[p] else None for p in ("p50","p99")}
        obj = dict(semantic=verdicts.get("current") or verdicts["baseline"], semantic_by_side=verdicts, sides=sides, ratios=ratios,
                   missing=sorted({k for r in rows for k in r["missing"]}))
        if compare_idle and name == "gateway-idle":
            verdict = PENDING
            if all(len(rows) == 2 * sides.get(s,{}).get("first_request_ns",{}).get("n",0)
                   and all(r["semantic"] == "PASS" for r in rows if r["side"] == s) for s in ("current","baseline")):
                verdict = "PASS" if sides["current"]["first_request_ns"]["p50"] <= sides["baseline"]["first_request_ns"]["p50"] else "FAIL"
            obj["first_request_vs_0ba4ff6"] = verdict
        result[name] = obj
    return result


def export(folder, data, stem="d52", *, series="d52"):
    write(folder / (stem + ".json"), data)
    lines = ["# " + series.upper() + " 测试收据", "", "每项保留原始计数。时长用 ns，停机占比用百万分比。p50、p99 取最近秩。"]
    if "revision" in data:
        lines.extend(["", "产品提交 `" + data["revision"] + "`，每个场景选取一次完成采集的基准试次。"
                      "诊断 ELF 的 SHA-256 随试次记录。[机器可读收据](baseline.json) · [原始场景记录](baseline-source.json.gz)"])
    lines += ["", "| 场景 | 语义 | 缺少的测量或见证 |", "|---|---|---|"]
    for name, obj in data["cases"].items():
        verdict = obj["semantic"]
        if len(obj["semantic_by_side"]) > 1:
            verdict += "，对照 " + obj["semantic_by_side"]["baseline"]
        for r in data["trials"]:
            if r["case"] == name and r.get("failure_evidence"):
                verdict += "，" + r["failure_evidence"]
                break
        if "first_request_vs_0ba4ff6" in obj:
            verdict += "，首请求对照 " + obj["first_request_vs_0ba4ff6"]
        lines.append(f"| {name} | {verdict} | {', '.join(obj['missing']) or '齐全'} |")
    lines += ["", "| 场景 | 指标 | ELF | 样本数 | p50 | p99 | 当前/对照 p50 | 当前/对照 p99 |",
              "|---|---|---|---:|---:|---:|---:|---:|"]
    for name, obj in data["cases"].items():
        for side, fields in obj["sides"].items():
            for key, stats in fields.items():
                ratios = obj["ratios"].get(key,{}) if side == "current" else {}
                ratio = [f"{ratios[p]:.4g}" if ratios.get(p) is not None else "—" for p in ("p50","p99")]
                lines.append(f"| {name} | {key} | {side} | {stats['n']} | {stats['p50']} | {stats['p99']} | {' | '.join(ratio)} |")
    (folder / (stem + ".md")).write_text("\n".join(lines) + "\n")


def main(argv, *, series="d52"):
    fields = FIELDS if series == "d52" else {name: list(spec["metrics"]) for name, spec in D53.items()}
    p = argparse.ArgumentParser(prog="bench.py " + series, description=__doc__)
    p.add_argument("--kernel", type=Path, required=True)
    p.add_argument("--baseline-kernel", type=Path)
    p.add_argument("--baseline-commit", help="对照的构建提交，0ba4ff6 启用首次请求延迟断言")
    p.add_argument("--case", dest="cases", action="append", choices=fields)
    p.add_argument("--kernel-commit", help="当前 ELF 的构建提交")
    p.add_argument("--rounds", type=int, default=1)
    p.add_argument("--out", type=Path, default=ROOT / "tests/results" / series)
    a = p.parse_args(argv)
    if a.rounds < 1 or a.baseline_commit and not a.baseline_kernel:
        p.error("轮数必须大于零，--baseline-commit 需要 --baseline-kernel")
    folder = a.out.resolve()
    folder.mkdir(parents=True, exist_ok=True)
    if any(folder.iterdir()):
        p.error("请选择空的 --out 目录，以保留原始试次")
    kernels = {"current":a.kernel.resolve()}
    if a.baseline_kernel:
        kernels["baseline"] = a.baseline_kernel.resolve()
    for path in kernels.values():
        if not path.is_file():
            p.error("缺内核 ELF " + str(path))
    pins = {side:dict(path=str(path), sha256=digest_file(path)) for side,path in kernels.items()}
    if a.kernel_commit:
        pins["current"]["commit"] = a.kernel_commit
    if a.baseline_commit:
        pins["baseline"]["commit"] = a.baseline_commit
    cases = list(dict.fromkeys(a.cases or fields))
    trials = []
    compare_idle = pins.get("baseline", {}).get("sha256") == IDLE_BASELINE_SHA256 or bool(
        re.fullmatch(r"0ba4ff6(?:[0-9a-f]{33})?", a.baseline_commit or ""))
    for turn in range(1, a.rounds + 1):
        for group, slot, side in schedule([series + "-" + name for name in cases], False, turn - 1):
            if side not in kernels:
                continue
            raw = folder / f"r{turn}-{group}-{slot}-{side}"
            raw.mkdir()
            seeds = [17] if series == "d52" else D53[group[4:]].get("seeds", [17])
            for seed in seeds:
                trial_dir = raw if len(seeds) == 1 else raw / str(seed)
                trial_dir.mkdir(exist_ok=True)
                sample = dict(case=group[4:], round=turn, side=side, sha256=pins[side]["sha256"],
                              started=time.time(), host_before=host_sample(), commands=[],
                              directory=str(trial_dir.relative_to(folder)))
                command = ["node", "tests/run-scenarios.mjs", "--kernel", kernels[side], "--jobs", 1, "--medium", "tmpfs",
                           "--sparse", "--seeds", seed, "--report", trial_dir/"scenario.json", group]
                rc = run(trial_dir, sample, command, extra={"AGENT_OS_D52_RAW":str(trial_dir/"trace")}, timeout=760)
                try:
                    path = trial_dir / "scenario.json"
                    case = json.loads(path.read_bytes())["cases"][group]
                    sample.update(trial_result(group[4:], case, series=series), source_sha256=digest_file(path))
                    if rc and case["status"] != "FAIL":
                        raise ValueError(f"场景运行器退出 {rc}")
                except (KeyError, OSError, ValueError) as exc:
                    sample.update(semantic=PENDING, measurements=PENDING, missing=fields[group[4:]], observations={},
                               reason=str(exc), runner_failed=True)
                sample.update(ended=time.time(), host_after=host_sample())
                write(trial_dir/"receipt.json", sample)
                trials.append(sample)
                print(group, side, sample["semantic"], sample["measurements"], flush=True)
    results = summary(trials, series == "d52" and compare_idle)
    export(folder, dict(schema=1, kernels=pins, trials=trials, cases=results), series, series=series)
    return int(any(r.get("runner_failed") or r["side"] == "current" and r["semantic"] == "FAIL" for r in trials)
               or any(c.get("first_request_vs_0ba4ff6") == "FAIL" for c in results.values()))
