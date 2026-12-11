"""Count fixed provider responses by submitted task, role and requested tool."""
from collections import Counter, defaultdict
import json

from q1.metrics import read


def gateway_counts(path, order):
    if not path.is_file():
        return {}
    result = defaultdict(Counter)
    with path.open() as stream:
        for line in stream:
            row = json.loads(line)
            i, role = row.get("index"), row.get("role")
            if type(i) is int and 0 <= i < len(order) and row.get("task") == order[i] and role:
                result[i][role, row.get("tool") or "无工具"] += 1
    return result


def linux_counts(path, cli, sessions):
    result = {}
    for row in read(path,{}).get("sessions",[]):
        key = str(row.get("session"))
        tools, n = row.get("fixed_tools"), row.get("model_calls")
        if key not in sessions or row.get("task") != sessions[key] or not isinstance(tools,list) or type(n) is not int or n < len(tools):
            continue
        counts = Counter((cli, ".".join(v for v in tool if v)) for tool in tools)
        if n > len(tools):
            counts[cli,"无工具"] = n-len(tools)
        result[key] = counts
    return result


def archived_gateway(path):
    counts = defaultdict(Counter)
    if path.is_file():
        with path.open() as stream:
            for line in stream:
                row = json.loads(line)
                counts[row['message'],row['index'],row['task']][row['role'],row.get('tool') or '无工具'] += 1
    return counts


def breakdown(instances, counts, totals):
    grouped, missing = defaultdict(Counter), set()
    for key, task in instances:
        if key in counts:
            grouped[task].update(counts[key])
        else:
            missing.add(task)
    return {task:[dict(role=r,tool=t,calls=n) for (r,t),n in sorted(v.items())]
            for task,v in grouped.items() if task not in missing and sum(v.values()) == totals.get(task)}
