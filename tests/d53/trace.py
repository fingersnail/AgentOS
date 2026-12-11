"""Audit D53 observations from an existing workload run with a pinned guest ELF."""
import argparse
import heapq
import json
from collections import defaultdict
from pathlib import Path

from benchmarks.core import require
from benchmarks.artifacts import digest_file

PENDING = "前提未满足"
MEMORY = ("stack_pool_bytes", "largest_free_bytes", "heap_peak_bytes")


def read(path):
    return json.loads(path.read_bytes())


def chosen(index, sha, size, revision=None):
    run = read(index)
    require(run.get("kernel_sha256") == sha, "工作负载记录的内核指纹不符")
    if revision:
        require(run.get("kernel_commit") == revision, "工作负载记录的构建提交不符")
    eligible = [t for t in run["trials"] if t.get("side") == "guest" and t.get("size") == size
                and t.get("variant") == "full" and not t.get("warmup")]
    require(bool(eligible), f"找不到指定的 {size} guest-full 试次")
    for trial in eligible:
        folder = (index.parent / trial["directory"]).resolve()
        require(folder.parent == index.parent.resolve(), "试次目录超出 run.json 所在目录")
        yield folder, trial


def memory(index, sha, revision=None):
    folder, trial = next(chosen(index, sha, 10000, revision))
    result = read(folder / "result.json")
    require(result == trial, "万身份原始试次与索引不符")
    host = read(folder / "qemu-host.json")
    require({c["cpu"] for c in host["vcpus"]} == set(range(8)), "需要八个实测 vCPU")
    sources = {p.name: digest_file(p) for p in (index, folder / "result.json", folder / "qemu-host.json")}
    gaps = []
    geometry = folder / "d53-guest.json"
    if geometry.is_file():
        require(read(geometry) == {"vcpus": 8, "memory_mib": 1024, "identities": 10000}, "回放配置不符")
        sources[geometry.name] = digest_file(geometry)
    else:
        gaps.append("缺来宾 1024 MiB 配置收据")
    series = folder / "d53-memory.jsonl"
    samples = []
    if series.is_file():
        with series.open() as stream:
            for line in stream:
                row = json.loads(line)
                require(all(type(row.get(k)) is int and row[k] >= 0 for k in ("ns", *MEMORY)), "内存采样字段错误")
                require(not samples or row["ns"] > samples[-1]["ns"], "内存采样时钟没有递增")
                require(not samples or row["heap_peak_bytes"] >= samples[-1]["heap_peak_bytes"], "堆峰值倒退")
                samples.append({k: row[k] for k in ("phase", "ns", *MEMORY)})
        sources[series.name] = digest_file(series)
    if len(samples) < 2 or samples[0]["phase"] != "start" or samples[-1]["phase"] != "end":
        gaps.append("缺覆盖首尾的 stack_pool_bytes、largest_free_bytes、heap_peak_bytes")
    summary_path = folder / "guest-summary.json"
    score_path = folder / "model-check.json"
    completed_turns = None
    planned_turns = None
    if summary_path.is_file() and score_path.is_file():
        summary, score = read(summary_path), read(score_path)
        sources.update({p.name: digest_file(p) for p in (summary_path, score_path)})
        completed_turns, planned_turns = summary.get("completed_turns"), score.get("planned_turns")
        if not planned_turns or completed_turns != planned_turns or summary.get("failed_turns") != 0:
            gaps.append(f"完成回合 {completed_turns}/{planned_turns}")
    else:
        gaps.append("缺回放完成回合与模型核对原件")
    if trial["status"] not in ("PASS", "MEASURED"):
        gaps.append(f"原始回放状态 {trial['status']}")
    return dict(status=PENDING if gaps else "PASS", reason="；".join(gaps), calls=trial["calls"],
                workload_status=trial["status"], completed_turns=completed_turns, planned_turns=planned_turns, files=sources, samples=samples)


def group_invariants(records):
    """Join group lifetimes, return positions and notifications using stable group IDs."""
    intervals, commits, notifications = {}, [], []
    gaps = set()
    lost = False
    for row in records:
        kind = row.get("kind")
        if kind is None:
            gaps.add("记录种类")
            continue
        if kind == "lost":
            lost = True
        elif kind == "group":
            key = row.get("group")
            if key is None:
                gaps.add("组标识")
                continue
            require(key not in intervals, "重复组区间")
            if any(row.get(k) is None for k in ("start_ns", "end_ns", "start_cpu", "end_cpu")):
                gaps.add("组的起止时间与 CPU")
            if row.get("start_ns") is not None and row.get("end_ns") is not None:
                require(row["start_ns"] <= row["end_ns"], "倒置的组区间")
            intervals[key] = row
        elif kind == "return":
            if row.get("op") == "end_group" and row.get("result") == "InvalidData":
                raise ValueError(f"end_group 返回 InvalidData，组 {row.get('group')}")
            if row.get("op") is None or row.get("result") is None:
                gaps.add("返回操作与状态")
            if row.get("result") == "Ok":
                commits.append(row)
        elif kind == "event":
            notifications.append(row)
        else:
            raise ValueError(f"未知批组记录 {kind}")
    if not commits or not intervals:
        gaps.add("组的起止核、时间、commit_changes/end_group 的返回位置")
    if lost:
        gaps.add("采集溢出")
    ends = {}
    for r in commits:
        if r.get("op") == "end_group":
            if r.get("group") is None:
                gaps.add("end_group 的组标识")
            else:
                ends[r["group"]] = r
    overlap = migrations = 0
    active = defaultdict(list)
    if any(group not in ends for group in intervals):
        gaps.add("组结束记录")
    timed = ((group, row) for group, row in intervals.items()
             if all(row.get(k) is not None for k in ("start_ns", "end_ns", "start_cpu", "end_cpu")))
    for group, row in sorted(timed, key=lambda item: item[1]["start_ns"]):
        migrations += row["start_cpu"] != row["end_cpu"]
        # Start points on the same CPU, with the first group still open.
        on_cpu = active[row["start_cpu"]]
        while on_cpu and on_cpu[0] <= row["start_ns"]:
            heapq.heappop(on_cpu)
        overlap += len(on_cpu)
        heapq.heappush(on_cpu, row["end_ns"])
    if not (overlap or migrations):
        gaps.add("未观察到同核组重叠或组内迁核")
    by_group = defaultdict(list)
    for event in notifications:
        if event.get("group") is None:
            gaps.add("事件的组标识")
        else:
            by_group[event["group"]].append(event)
    if not notifications:
        gaps.add("组内对象事件的发布时间及顺序")
    for group in ends.keys() | by_group.keys():
        closing, committed = intervals.get(group), ends.get(group, {})
        expected = committed.get("changed_objects")
        if expected is None:
            gaps.add("按提交顺序列出的 changed_objects")
        events = by_group[group]
        if any(e.get("published_ns") is None or e.get("order") is None or "object" not in e for e in events):
            gaps.add("组内事件的对象、发布时间和提交序号")
            continue
        # Original stream order resolves simultaneous publications within this group.
        for prev, event in zip(events, events[1:]):
            require(prev["order"] < event["order"] and prev["published_ns"] <= event["published_ns"],
                    f"组 {group} 的对象事件与提交顺序不符")
        if expected is not None and not lost:
            require([e["object"] for e in events] == expected, f"组 {group} 的通知对象与提交序列不符")
        if not closing or closing.get("end_ns") is None:
            gaps.add("组结束时间")
        else:
            for event in events:
                require(event["published_ns"] >= closing["end_ns"],
                        f"组 {group} 的事件过早发布")
    return dict(status=PENDING if gaps else "PASS", reason="、".join(sorted(gaps)), same_cpu_overlaps=overlap,
                migrations=migrations, ok_returns=len(commits), notifications=len(notifications))


def websocket(index, sha):
    files, counts, reasons = {}, [], set()
    for folder, trial in chosen(index, sha, 128):
        path = folder / "gateway-outputs.json.timing.log"
        files[str(path.relative_to(index.parent))] = digest_file(path)
        snapshots = []
        with path.open("rb") as stream:
            for line in stream:
                if line.startswith(b"d53 websocket "):
                    row = json.loads(line[len(b"d53 websocket "):])
                    if row.get("round") == 10000:
                        snapshots.append(row)
        if not snapshots:
            reasons.add("缺 WebSocket 第 10000 轮的连接与读等待者快照")
        for row in snapshots:
            active, readers = row.get("connections"), row.get("waiters")
            if not active or readers is None:
                reasons.add("缺活动连接清单或等待者数")
                continue
            seen = set()
            for entry in readers:
                connection, count = entry.get("connection"), entry.get("count")
                if connection is None or count is None:
                    reasons.add("连接或等待者数缺项")
                    continue
                require(connection not in seen and type(count) is int and count >= 0, "等待者快照有重复或无效值")
                require(count <= 1, f"连接 {connection} 重复登记了 {count} 个读等待者")
                seen.add(connection)
                counts.append(dict(directory=trial["directory"], connection=connection, count=count))
            if seen != set(active):
                reasons.add("第 10000 轮连接清单与逐连接等待者不齐")
    return dict(status=PENDING if reasons else "PASS", reason="、".join(sorted(reasons)), connections=counts,
                run_sha256=digest_file(index), files=files)


def groups(index, sha):
    boots, files = [], {}
    for folder, trial in chosen(index, sha, 128):
        path = folder / "gateway-outputs.json.timing.log"
        with path.open("rb") as stream:
            boot = group_invariants(json.loads(line[len(b"d53 group "):])
                                    for line in stream if line.startswith(b"d53 group "))
        boots.append(dict(boot, directory=trial["directory"]))
        files[str(path.relative_to(index.parent))] = digest_file(path)
    reasons = sorted({r["reason"] for r in boots if r["status"] != "PASS"})
    totals = {key: sum(r[key] for r in boots) for key in ("same_cpu_overlaps", "migrations", "ok_returns", "notifications")}
    return dict(status=PENDING if reasons else "PASS", reason="；".join(reasons), boots=boots,
                run_sha256=digest_file(index), files=files, **totals)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("kind", choices=("groups", "memory", "websocket"))
    p.add_argument("run", type=Path)
    p.add_argument("sha256")
    a = p.parse_args()
    fn = {"groups": groups, "memory": memory, "websocket": websocket}[a.kind]
    print(json.dumps(fn(a.run.resolve(), a.sha256), ensure_ascii=False))


if __name__ == "__main__":
    main()
