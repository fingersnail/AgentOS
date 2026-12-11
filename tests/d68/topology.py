"""Freeze a rooted workload and retain the published wires behind each projected edge."""
from collections import Counter, defaultdict, deque
import hashlib
import json
from pathlib import Path
import random
import subprocess

from q1.trace import COMMIT, MANIFEST, records

FIXTURE = Path(__file__).with_name("trace-topology.json")


def sha(data):
    return hashlib.sha256(data).hexdigest()


def wire_graph(source):
    revision = subprocess.check_output(["git", "-C", source, "rev-parse", "HEAD"], text=True).strip()
    if revision != COMMIT or sha((source / "manifest.json").read_bytes()) != MANIFEST:
        raise ValueError("expected the pinned D31 publication")
    groups = {r["agent_id"]: r["group_id"] for r in records(source, "agents")}
    routes = defaultdict(list)
    watchers = []
    counts = Counter()
    for row in records(source, "wires"):
        if row["kind"] == "route":
            routes[row["group_id"], row["source"]].append((row["target"], row["wire_id"]))
        elif row["kind"] == "watch" and row["target"] in groups:
            counts[row["target"]] += 1
            if groups[row["target"]] == row["group_id"]:
                watchers.append(row)
    edges = defaultdict(dict)
    for watch in watchers:
        publisher, group = watch["target"], watch["group_id"]
        queue = deque([(watch["source"], [watch["wire_id"]])])
        seen = set()
        while queue:
            point, wires = queue.popleft()
            if point in seen:
                continue
            seen.add(point)
            if point in groups:
                if point != publisher and groups[point] == group:
                    edges[publisher].setdefault(point, wires)
            else:
                queue.extend((dst, wires + [wire]) for dst, wire in sorted(routes[group, point]))
    return groups, counts, edges


def project(source, hub=None):
    groups, raw, graph = wire_graph(source)
    hub = hub or min(graph, key=lambda node: (-len(graph[node]), node))
    if not graph.get(hub):
        raise ValueError(f"no same-group subscribers reachable from {hub}")
    # Starting from the hub, use one witnessed wake per Agent and wave. Preserve
    # non-tree subscriptions for ranking without publishing another wake on a cycle.
    names, queue, tree, depths = [hub], deque([hub]), [], {hub: 0}
    while queue:
        src = queue.popleft()
        for dst in sorted(graph[src]):
            if dst not in depths:
                depths[dst] = depths[src] + 1
                names.append(dst)
                tree.append((src, dst))
                queue.append(dst)
    index = {name: i for i, name in enumerate(names)}
    extra = [(src, dst) for src in names for dst in sorted(graph[src]) if (src, dst) not in tree]
    return dict(source="D31", commit=COMMIT, manifest_sha256=MANIFEST, group=groups[hub], agents=names,
                hub=0, tail=index[max(names, key=depths.get)], depth=max(depths.values()),
                fanout=len(graph[hub]), max_distinct_subscribers=max(map(len, graph.values())),
                max_inbound_watch_wires=max(raw.values()), inbound_watch_wires=[raw[name] for name in names],
                distinct_subscribers=[len(graph[name]) for name in names],
                edges=[[index[a], index[b]] for a,b in tree], ranking_edges=[[index[a], index[b]] for a,b in extra],
                witnesses=[dict(publisher=a, subscriber=b, wires=graph[a][b]) for a,b in tree + extra])


def synthetic(fanout, depth):
    if fanout < 1 or depth < 1:
        raise ValueError("fanout and depth must be positive")
    edges = [[0, i] for i in range(1, fanout + 1)]
    tail = 1
    for node in range(fanout + 1, fanout + depth):
        edges.append([tail, node])
        tail = node
    return dict(source="synthetic", agents=["hub", *(f"subscriber-{i}" for i in range(1, fanout + depth))],
                hub=0, tail=tail, edges=edges, ranking_edges=[], fanout=fanout, depth=depth)


def workload(topology, cores, load, waves, wave_us, engine, iterations, seed):
    first = len(topology["agents"])
    background = list(range(first, first + cores * load - 1))
    rng = random.Random(seed)
    roots = []
    for _ in range(waves):
        order = background.copy()
        rng.shuffle(order)
        roots.append(order + [topology["hub"]])
    return dict(nodes=first + len(background), edges=topology["edges"], ranking_edges=topology["ranking_edges"],
                hub=topology["hub"], tail=topology["tail"], roots=roots, cores=cores, load=load, seed=seed,
                iterations=iterations, engine=engine, wave_us=wave_us, topology=topology)


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("--hub")
    args = parser.parse_args()
    print(json.dumps(project(args.source, args.hub), indent=2))
