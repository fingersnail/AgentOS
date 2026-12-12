"""Run the homologous Q631 workload in QEMU or one installed Linux CLI session per agent."""
import argparse
import hashlib
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]
sys.path.insert(0, str(ROOT / "tests"))
from baselines.trace_cli import releases, run
from q1.trace_run import guest_trace


def read(path):
    return json.loads(path.read_bytes())


def lines(path):
    return [json.loads(line) for line in path.read_text().splitlines()]


def fixture():
    plan = read(ROOT / "tests/fixtures/t0317/smoke-input.json")
    group = plan["groups"]["G"]
    turn = group["turns"][0]
    message = group["messages"][0]
    model, tool = turn["phases"]

    def m(name, at, duration=4):
        return dict(model, segment_id=name, at_ms=at, duration_ms=duration)

    def t(name, at, duration, status="completed"):
        return dict(tool, segment_id=name, at_ms=at, duration_ms=duration, tool_status=status)

    cases = [
        ("overlap", "A0", 1, 1076, [m("m0", 1), t("a", 5, 871), t("b", 107, 871, "failed"), t("c", 208, 868)]),
        ("disjoint", "A0", 250, 610, [m("m1", 250), t("d", 254, 130), t("e", 530, 80)]),
        ("missing", "A0", 300, 670, [m("m2", 300), t("f", 310, 180), t("g", None, 110),
                                     t("h", 600, 70), dict(t("i", 640, None), window_anchor="recorded end only")]),
        ("boundary", "A0", 350, 2550, [t("j", 350, 2200), dict(m("m3", 470, None), window_anchor="recorded end only"),
                                        t("k", 650, 100)]),
        ("independent", "A1", 80, 84, [m("m4", 80)]),
    ]
    group["messages"], group["turns"] = [], []
    for name, owner, at, end, phases in cases:
        msg = "msg-" + name
        group["messages"].append(dict(message, message_id=msg, at_ms=at, receiver_agent_id=owner))
        group["turns"].append(dict(turn, agent_id=owner, turn_id="T-"+name, at_ms=at, end_ms=end,
                                   trigger_message_id=msg, phases=phases))
    return plan


def inspect(plan, side, out):
    turns = {turn["turn_id"].removeprefix("T-"): turn for turn in plan["groups"]["G"]["turns"]}
    entered = {r["turn_id"].removeprefix("T-"): r for r in lines(out / "wakes.jsonl")}
    finished = {r["turn_id"].removeprefix("T-"): r for r in lines(out / "finished.jsonl")}
    assert entered.keys() == finished.keys() == turns.keys()
    wake = read(out / "wake-check.json")
    assert all(wake[k] == 0 for k in ("missed", "duplicate", "wrong", "unexpected")), wake
    score = read(out / "model-check.json")
    assert score["expected"] == 5 and all(score[k] == 0 for k in ("missing", "duplicate", "wrong")), score
    summary = read(out / ("guest-summary.json" if side == "guest" else "linux-summary.json"))
    assert summary["tool_replay_behavior"] == "recorded-tool-overlap-v1"
    if side == "guest":
        assert summary["wake_output"] == "after-summary"
        assert summary["tool_phases"] == 11 and summary["missing_tool_durations"] == summary["recorded_tool_failures"] == 1
    indexes = {row[2].removeprefix("T-"): i for i, row in enumerate(releases(plan))}
    intervals = {}
    for name, turn in turns.items():
        expect = [p for p in turn["phases"] if p["kind"] == "tool"]
        row, end = entered[name], finished[name]
        assert row["step_ns"] - row["published_ns"] == row["elapsed_ns"] and row["step_ns"] <= end["finished"]
        if side == "guest":
            assert end["tool_effects"] == [[p["segment_id"], p["tool_status"]] for p in expect]
            spans = [(a, b) for kind, a, b in end["waits"] if kind == "tool"]
            assert end["wall_ns"] == end["system_ns"] + end["tool_exclusive_ns"] + end["model_wait_ns"]
        else:
            data = out / f"turn-{indexes[name]}"
            tools = [e for path in sorted(data.glob(".q1-spans-*.json")) for e in read(path)["tools"]]
            assert [(e["segment_id"], e["status"]) for e in tools] == [(p["segment_id"], p["tool_status"]) for p in expect]
            spans = [(e["start_ns"], e["end_ns"]) for e in tools]
        for p, (start, stop) in zip(expect, spans, strict=True):
            assert row["step_ns"] <= start <= stop <= end["finished"]
            assert stop - start == (p["duration_ms"] or 0)*1_000_000
            intervals[p["segment_id"]] = (start, stop)
    for before, after, offset in (("a", "b", 102), ("a", "c", 203), ("j", "k", 300)):
        start, stop = intervals[before]
        assert start + offset*1_000_000 <= intervals[after][0] < stop, (before, after, intervals)
    for before, after in (("d", "e"), ("f", "g"), ("g", "h"), ("h", "i")):
        assert intervals[before][1] <= intervals[after][0], (before, after, intervals)
    for before, after in (("overlap", "disjoint"), ("disjoint", "missing"), ("missing", "boundary")):
        assert finished[before]["finished"] <= entered[after]["step_ns"]
    assert entered["independent"]["previous_end_ns"] is None
    return dict(side=side, method=summary["tool_replay_behavior"], turns=len(entered), models=score["expected"],
                tools=len(intervals), failed_tools=1, missing_durations=1,
                overlap_span_ns=max(intervals[k][1] for k in "abc")-intervals["a"][0],
                overlap_sum_ns=sum(intervals[k][1]-intervals[k][0] for k in "abc"),
                crossing_start_delta_ns=intervals["k"][0]-intervals["j"][0], intervals_ns=intervals)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("side", choices=("guest", "codex", "claude", "dsh"))
    p.add_argument("directory", type=Path)
    p.add_argument("--kernel", type=Path)
    a = p.parse_args()
    plan = fixture()
    dest = a.directory.resolve()
    dest.mkdir(parents=True, exist_ok=False)
    path = dest / "input.json"
    path.write_text(json.dumps(plan, sort_keys=True, separators=(",", ":"))+"\n")
    run_dir = dest / "run"
    if a.side == "guest":
        if a.kernel is None:
            p.error("the guest arm requires --kernel")
        result = guest_trace(path, run_dir, 90, {"TRACE_TURN_DETAIL": 1}, a.kernel.resolve())
    else:
        run_dir.mkdir()
        result, _ = run(a.side, plan, run_dir, 90)
    if result["status"] != "PASS":
        raise ValueError(result)
    record = inspect(plan, a.side, run_dir)
    record["input_sha256"] = hashlib.sha256(path.read_bytes()).hexdigest()
    if a.kernel:
        record["elf_sha256"] = hashlib.sha256(a.kernel.read_bytes()).hexdigest()
    (dest/"verification.json").write_text(json.dumps(record, indent=2)+"\n")
    print(a.side, record["turns"], record["models"], record["tools"], record["overlap_span_ns"])


if __name__ == "__main__":
    main()
