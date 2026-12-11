"""Read original-task receipts without changing another worktree's measurements."""
from collections import Counter, defaultdict
import json
from pathlib import Path
import random

from benchmarks.core import nearest_rank
from q1.metrics import qemu_resources, read
from q1.call_counts import archived_gateway, breakdown, gateway_counts, linux_counts
from q1.terminalbench import COMMIT, SUITE
from benchmarks.artifacts import optional_csv_rows as rows

SIZES = (1, 16, 128)
DELAYS = ("none", "uniform")
SEED = 17
MIX = "terminal-mix"


def ordered(size, title, seed=SEED):
    if size == 1:
        return [title]
    names = list(SUITE)
    random.Random(seed).shuffle(names)
    return [names[i % len(names)] for i in range(size)]


def calls_by_task(pairs):
    totals = defaultdict(list)
    for task, calls in pairs:
        totals[task].append(calls)
    return {k: sum(map(int, counts)) if all(v not in (None, "") for v in counts) else None
            for k, counts in totals.items()}


def direct(root):
    for p in sorted(root.glob("r*-n*-f*/batch.json")):
        b = read(p)
        jobs = sorted(read(p.parent/"jobs.json", []), key=lambda r:r["index"])
        checks = read(p.parent/"checks.json", [])
        hashes = read(p.parent/"d41.json", [])
        acct = read(p.parent/"account.json", {})
        if not jobs or b["count"] not in SIZES:
            continue
        order = [r["task"] for r in jobs]
        times = sorted(r["latency_ns"] for r in jobs if r.get("latency_ns") is not None)
        elapsed = b.get("elapsed_ns")
        window = qemu_resources(p.parent)
        yield dict(side="direct", delay="shared", size=b["count"], title=order[0] if b["count"]==1 else MIX,
                   round=b["repeat"], order=order, seed=None, source=str(p), transport="zero-model",
                   eligible=False, status="REFERENCE", upstream=b.get("upstream"), commit=b.get("kernel_commit"),
                   first=sum(r["passed"] for r in checks), checked=len(checks),
                   equal=sum(r["reference_equal"] is True for r in hashes), attempts=len(jobs),
                   wall_ns=elapsed, p99_ns=nearest_rank(times, .99) if times else None,
                   throughput=len(jobs)*1e9/elapsed if elapsed else None,
                   cpu_ns=window["cpu_ns"], host_window_ns=window["host_window_ns"], rss_bytes=window["peak_rss_bytes"],
                   lifetime_cpu_ns=acct.get("user_ns", 0) + acct["system_ns"] if "system_ns" in acct else None, guest_bytes=b.get("peak_bytes"),
                   calls_by_task={t:0 for t in order}, calls=0, input_tokens=0, output_tokens=0)


def guest_calls(directory, order):
    path = directory/"delay.jsonl"
    if not path.is_file():
        return {}
    counts = Counter()
    for line in path.read_text().splitlines():
        call = json.loads(line)
        if call.get("status")=="complete":
            counts[call["session"]] += 1
    # The submitted task index is zero based. Missing session accounting stays unknown.
    if set(counts)!=set(range(len(order))):
        return {}
    return calls_by_task(zip(order, (counts[i] for i in range(len(order)))))


def gateway(root):
    stages = read(root/"stages.json", [])
    historical_calls = archived_gateway(root/"provider.jsonl") if stages else {}
    history = {Path(r["trial"]).parts[-2:]:r for r in stages}
    paths = [root/"run.json"] if (root/"run.json").is_file() else sorted(root.glob("q1-tasks-*/run.json"))
    if stages:
        paths = sorted(root.glob("*/q1-tasks-*/run.json"))
    for p in paths:
        run = read(p)
        host = run.get("host", {})
        disabled = defaultdict(dict)
        for v in run.get("trials", []):
            if (v.get("side")=="guest" and not v.get("warmup") and v.get("status")=="MEASURED"
                    and v.get("switch_verified") is True
                    and v.get("variant") in ("no-wait","no-context","no-model")
                    and v.get("provider_type")=="fixed-tool-calls" and v.get("reference_equal_count")==v["size"]
                    and v.get("wall_ns") is not None):
                key = (tuple(v["task_order"]),v["seed"],v["trial"],v.get("model_delay"),v.get("upstream_commit"))
                disabled[key][v["variant"]] = v["wall_ns"]
        for t in run.get("trials", []):
            if t.get("side")!="guest" or t.get("variant")!="full" or t.get("warmup") or t.get("size") not in SIZES:
                continue
            size = t["size"]
            order = t.get("task_order", [])
            folder = t.get("directory", f"{size}-guest-full-{t['trial']}")
            stage = history.get((p.parent.name,folder), {})
            delay = t.get("model_delay", "none")
            if delay not in DELAYS:
                continue
            title = order[0] if size==1 and order else MIX if size>1 else next(
                (name for name in SUITE if name in folder), "unknown")
            fixed = t.get("provider_type")=="fixed-tool-calls" and "model_delay" in t
            current = fixed and host.get("provider_tcp_nodelay") is True
            calls = (calls_by_task((r["task"], r["completed_model_calls"]) for r in stage["tasks"])
                     if stage else guest_calls(p.parent/folder,order))
            completed = t.get("completed",0)
            attributed = gateway_counts(p.parent/folder/"provider.jsonl",order)
            if stage and not attributed:
                for row in stage["tasks"]:
                    key = row.get('message'),row.get('id'),row['task']
                    if key in historical_calls:
                        attributed[row['id']] = historical_calls[key]
            details = breakdown(enumerate(order),attributed,calls)
            eligible = (current and t.get("status")=="MEASURED" and t.get("seed")==SEED and t.get("upstream_commit")==COMMIT
                        and order==ordered(size,title) and t.get("reference_equal_count")==size and completed==size
                        and t.get("passed") is not None and t.get("calls") and sum(calls.values())==t["calls"])
            yield dict(side="full", delay=delay, size=size, title=title, round=t["trial"]+1,
                       trial_directory=str(p.parent/folder),
                       file_interface="file-interface-v2" if (p.parent/folder/"file-interface-v2.json").is_file() else "file-interface-v1",
                       order=order, seed=t.get("seed"), source=str(p), upstream=t.get("upstream_commit"),
                       commit=host.get("kernel_commit"), elf=run.get("kernel_sha256"),
                       transport="TCP_NODELAY" if current else "historical", eligible=bool(eligible),
                       status=t.get("status","PENDING"), reason=t.get("reason"), first=t.get("passed"),
                       checked=completed, equal=t.get("reference_equal_count"), attempts=size,
                       disabled_wall=disabled.get((tuple(order),t.get("seed"),t["trial"],delay,t.get("upstream_commit")),{})
                       if t.get("switch_verified") is True else {},
                       wall_ns=t.get("wall_ns"), p99_ns=t.get("latency_p99_ns"), throughput=t.get("throughput_per_s"),
                       cpu_ns=t.get("cpu_ns") if t.get("resource_window") == "workload" else None,
                       host_window_ns=t.get("host_window_ns"), initial_rss_bytes=t.get("initial_rss_bytes"),
                       peak_rss_growth_bytes=t.get("peak_rss_growth_bytes"), rss_bytes=t.get("peak_rss_bytes") if t.get("resource_window") == "workload" else None, input_tokens=t.get("input_tokens"),
                       output_tokens=t.get("output_tokens"), calls_by_task=calls, call_details=details, calls=t.get("calls") or (sum(calls.values()) if calls else None))


def linux(root):
    for delay in DELAYS:
        folder = root/delay
        series = read(folder/"series.json", {})
        for r in series.get("rounds", []):
            if r.get("warmup"):
                continue
            path = folder/r["directory"]
            # A round can finish its own export before the series coordinator indexes it.
            graded = "original_checks" in r or "original_checks" in read(path/"summary.json",{})
            if not graded or not all((path/f).is_file() for f in ("sessions.csv","batches.csv")):
                capture = path/"guest/host-qemu.json"
                captured = len(read(capture,{}).get("trials",{}))
                reason = r.get("grading","等待原版检查及正式 CSV")
                yield dict(side="linux", delay=delay, round=r["directory"], status="PENDING", eligible=False,
                           reason=f"已采集 {captured} 批，{reason}" if captured else reason,
                           source=str(capture if captured else folder/"series.json"))
                continue
            sessions = defaultdict(list)
            def key(row, title):
                return (row["requested"], row["cli"], row["scheduler"], row["interpreter"], row[title])
            for s in rows(path/"sessions.csv"):
                sessions[key(s,"batch_task")].append(s)
            for b in rows(path/"batches.csv"):
                size, cli, scheduler, interpreter, title = key(b,"task")
                group = sorted(sessions.pop(key(b,"task"),[]),key=lambda s:int(s["session"]))
                size = int(size)
                if size not in SIZES or title not in (*SUITE,MIX):
                    continue
                order = [s["task"] for s in group]
                checks = [read(path/s["check_record"],{}) if s.get("check_record") else {} for s in group]
                original = all(c.get("upstream_commit")==COMMIT and c.get("task")==s["task"] and
                               s.get("answer_sha256") and c.get("sha256")==s["answer_sha256"] and isinstance(c.get("first"),dict)
                               and type(c["first"].get("passed")) is bool and str(c["first"]["passed"])==s.get("first_passed")
                               for c,s in zip(checks,group))
                equal = sum(s.get("matches_checked_answer")=="True" for s in group)
                calls = calls_by_task((s["task"],s.get("model_calls")) for s in group)
                session_tasks = {s["session"]:s["task"] for s in group}
                detail_path = path/"guest/raw"/f"{size}-{cli}-{scheduler}-{interpreter}-{title}.json"
                details = breakdown(session_tasks.items(),linux_counts(detail_path,cli,session_tasks),calls)
                profile = read(path / "guest/environment.json", {}).get("measurement")
                transport = series.get("tcp_nodelay") is True and (delay=="none" or r.get("wire_verified") is True)
                eligible = (series.get("mode")==delay and series.get("seed")==SEED and series.get("tasks")==list(SUITE)
                            and profile != "diagnostic-only" and not series.get("timing") and transport and order==ordered(size,title)
                            and len({s["session"] for s in group})==size and equal==size and original
                            and all(v is not None for v in calls.values()) and not r.get("collect_rc"))
                def metric(k):
                    value = b.get(k)
                    return float(value) if value not in (None,"") else None
                yield dict(side="linux", delay=delay, size=size, title=title, cli=cli, scheduler=scheduler,
                           file_interface=series.get("interface", "file-interface-v1"),
                           interpreter=interpreter, round=int(r["directory"].removeprefix("round-")), order=order,
                           seed=series.get("seed"), upstream=COMMIT if original and group else None,
                           collector=series.get("revision"), source=str(path/"batches.csv"),
                           transport="TCP_NODELAY" if transport else "unverified", eligible=bool(eligible),
                           status="GRADED" if original and group else "INCOMPLETE",
                           reason=None if original and group else "部分原版首检或答卷摘要缺失或不符",
                           attempts=len(group), checked=sum(bool(c.get("first")) for c in checks),
                           first=sum(s.get("first_passed")=="True" for s in group), equal=equal,
                           wall_ns=metric("window_ns"), p99_ns=metric("wall_p99_ns"), throughput=metric("checked_per_s"),
                           cpu_ns=metric("host_cpu_ns"), host_window_ns=metric("host_window_ns"), rss_bytes=metric("host_peak_rss_bytes"),
                           initial_rss_bytes=metric("host_initial_rss_bytes"), peak_rss_growth_bytes=metric("host_peak_rss_growth_bytes"),
                           guest_bytes=metric("guest_peak_bytes"), calls_by_task=calls,call_details=details,
                           calls=sum(calls.values()) if calls and None not in calls.values() else None)
