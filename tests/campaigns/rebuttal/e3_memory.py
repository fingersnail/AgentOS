"""Review an E3 Linux arm using its original trace, turn journals and global OOM dump."""
from collections import Counter, defaultdict
import hashlib
import json
from pathlib import Path
import re
import sys

from export import linux_guest_oom


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def kernel_memory(arm, tree):
    """Read the task table at the first confirmed global kill in a failed arm."""
    status = "failed" if tree["exit_code"] else "complete"
    victims = linux_guest_oom(arm, dict(deployment_type=tree["deployment"], status=status))
    if not victims:
        return dict(first=None, confirmed_global_kills=0)
    victim = min(victims, key=lambda row: row["oom_line"])
    groups = defaultdict(Counter)
    columns = {}
    memory = {}
    with (arm/"serial.log").open(errors="replace") as stream:
        for number, line in enumerate(stream, 1):
            if number == victim["oom_line"]:
                if not columns or not groups:
                    raise ValueError(f"missing task table before global OOM in {arm}")
                first = dict(at_s=float(line.split("]", 1)[0][1:]), by_comm=dict(groups),
                             node_memory=memory, victim=victim)
                return dict(first=first, confirmed_global_kills=len(victims))
            if "Mem-Info:" in line:
                memory = {}
            node = re.search(r"Node 0 active_anon:(\d+)kB inactive_anon:(\d+)kB .*? shmem:(\d+)kB", line)
            if node:
                memory = dict(zip(("active_anon_kib", "inactive_anon_kib", "shmem_kib"), map(int, node.groups())))
            if "Tasks state (memory values in pages)" in line or "oom-kill:" in line:
                groups.clear()
                columns.clear()
            elif "[  pid  ]" in line:
                names = line.split("]", 2)[-1].split()
                columns = {name: names.index(name) for name in ("uid", "rss_anon", "name")}
            elif columns:
                task = re.match(r"^\[\s*[\d.]+\]\s+\[\s*\d+\]\s+(.+)", line)
                if task:
                    fields = task[1].split(maxsplit=columns["name"])
                    group = groups[fields[columns["name"]].strip()]
                    anon = int(fields[columns["rss_anon"]])
                    group["processes"] += 1
                    group["anon_pages"] += anon
                    group["max_anon_pages"] = max(group["max_anon_pages"], anon)
                    group["workload_uid_processes"] += int(fields[columns["uid"]] == "1000")
    raise ValueError(f"missing confirmed OOM line in {arm}")


def journal(path):
    with path.open() as stream:
        for line in stream:
            yield json.loads(line)


def high_water(events):
    active = peak = 0
    for _, change in sorted(events):  # half-open intervals, release before acquire on a tie
        active += change
        peak = max(active, peak)
    return peak


def review(arm, plan):
    tree = json.loads((arm/"guest-tree.json").read_bytes())
    data = arm/"data"
    files = [arm/"guest-tree.json", arm/"deployment.json", arm/"placement.json", arm/"serial.log",
             data/"wakes.jsonl", data/"finished.jsonl"]
    lifecycle = data/"client-lifecycle.jsonl"
    if lifecycle.exists():
        files.append(lifecycle)
    hashes = {str(p.relative_to(arm)): digest(p) for p in files}
    if (arm/"receipt.json").is_file():
        evidence = json.loads((arm/"receipt.json").read_bytes())["evidence"]
        for name in hashes.keys() & evidence.keys():
            if hashes[name] != evidence[name]:
                raise ValueError(f"sealed receipt mismatch for {arm/name}")
        hashes["receipt.json"] = digest(arm/"receipt.json")
    if digest(plan) != tree["plan_sha256"]:
        raise ValueError(f"{arm}: paired trace hash mismatch")
    trace = json.loads(plan.read_bytes())
    wakes, ends, owners = {}, {}, set()
    for name, rows, dest in (("wake", data/"wakes.jsonl", wakes), ("finish", data/"finished.jsonl", ends)):
        for row in journal(rows):
            key = row["instance"], row["turn_id"]
            if key in dest:
                raise ValueError(f"duplicate {name} for {key}")
            dest[key] = row
            if name == "wake":
                owners.add((row["instance"], row["agent_id"]))
    for key, row in ends.items():
        if wakes[key]["step_ns"] > row["finished"] or wakes[key]["published_ns"] != row["delivered"]:
            raise ValueError(f"inconsistent completion for {key}")
    finishes = [(r["finished"], -1) for r in ends.values()]
    result = dict(arm=str(arm), plan=str(plan), plan_sha256=tree["plan_sha256"],
                  requested_agents=trace["requested_agents"], actual_agents=trace["actual_agents"],
                  planned_turns=sum(len(trace["groups"][c["template"]]["turns"]) for c in trace["copies"]),
                  entered=len(wakes), finished=len(ends), entered_owners=len(owners),
                  peak_entered_unfinished=high_water([(r["step_ns"], 1) for r in wakes.values()] + finishes),
                  peak_published_unfinished=high_water([(r["published_ns"], 1) for r in wakes.values()] + finishes),
                  guest_tree=tree, kernel=kernel_memory(arm, tree), sha256=hashes)
    if lifecycle.exists():
        active, reaped = {}, Counter()
        peak = spawned = 0
        for row in journal(lifecycle):
            key = row["instance"], row["turn_id"]
            if row["event"] == "spawn" and key not in active:
                active[key] = row["pid"]
                spawned += 1
                peak = max(peak, len(active))
            elif row["event"] == "reap" and active.pop(key) == row["pid"]:
                reaped[row["returncode"]] += 1
            else:
                raise ValueError(f"inconsistent client lifecycle: {row}")
        result["client_handles"] = dict(spawned=spawned, peak=peak, reaped=dict(reaped), outstanding=len(active))
    return result


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit("usage: e3_memory.py ARM_DIRECTORY PAIRED_TRACE.json")
    print(json.dumps(review(Path(sys.argv[1]), Path(sys.argv[2])), indent=2))
