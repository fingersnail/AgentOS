"""D42 matrix and D38 trial ledger from native and Linux original-check receipts."""
import argparse
from collections import Counter, defaultdict
import csv
from io import StringIO
import json
from pathlib import Path
from statistics import median, stdev

from q1.terminalbench import SUITE
from q1.terminal_sources import DELAYS, MIX, SIZES, direct, gateway, linux

FIELDS = ("side","cli","scheduler","interpreter","delay","size","title","round","status","eligible","attempts","first",
          "checked","equal","wall_ns","p99_ns","throughput","cpu_ns","rss_bytes","guest_bytes","calls","calls_by_task",
          "call_details","input_tokens","output_tokens","order","seed","transport","upstream","commit","elf","collector","disabled_wall","reason","source")
MODES = (("off","default"),("on","resident"),("on","default"),("off","resident"))


def sources(repo, trees):
    local = repo/"tests/results/closeout"
    def choose(name, tree, fallback):
        old = next((p/fallback for p in trees if p.name==tree and (p/fallback).exists()), None)
        return local/name if (local/name).exists() or not old else old
    return dict(direct=choose("direct","stream","target/t0159/terminal"),
                full=choose("full","stream","target/t0147/d38"),
                linux=choose("linux","base","tests/results/t0155/terminal-final"))


def collect(paths):
    full_roots = paths["full"] if isinstance(paths["full"],list) else [paths["full"]]
    data = [*direct(paths["direct"]),*(row for root in full_roots for row in gateway(root)),*linux(paths["linux"])]
    earlier = paths["linux"].with_name("terminal-paired")
    if paths["linux"].name=="terminal-final" and earlier.is_dir():
        for row in linux(earlier):
            data.append(dict(row, eligible=False, status="EARLIER "+row["status"],
                             reason="较早采集，另列；"+str(row.get("reason") or "")))
    return data


def csv_text(data, fields):
    output = StringIO()
    w = csv.DictWriter(output,fields,lineterminator="\n")
    w.writeheader()
    for row in data:
        w.writerow({k: json.dumps(v,ensure_ascii=False,separators=(",",":")) if isinstance(v,(list,dict)) else v
                    for k,v in row.items() if k in fields})
    return output.getvalue()


def measured_cell(group, pending):
    if not group:
        return pending
    walls = [r["wall_ns"]/1e9 for r in group if r.get("wall_ns") is not None]
    timing = f"{median(walls):.3g} ± {stdev(walls):.2g}" if len(walls)>1 else f"{walls[0]:.3g}" if walls else pending
    first = sum(r.get("first") or 0 for r in group)
    attempts = sum(r.get("attempts") or 0 for r in group)
    return f"{timing} ({len(walls)}/{len(group)}轮, {first}/{attempts}首检)"


def difference(values):
    if len(values)<2:
        return 0
    m, sd = median(values), stdev(values)
    return int(m>sd)-int(m< -sd)


def compare(full, baseline, attribution=()):
    def trials(group):
        return {r["round"]:r for r in group if r.get("eligible") and r.get("wall_ns") is not None}
    a, b = trials(full), trials(baseline)
    # The closeout protocol has three formal rounds. An extra, repeated or failed attempt
    # must not disappear when matching cohorts from independent guest deployments.
    if (len(full)!=len(a) or len(baseline)!=len(b) or set(a)!=set(b) or
            set(a)!=set(range(1,len(a)+1)) or len(a)<3):
        return "待配对"
    if any(a[i]["first"]!=b[i]["first"] or a[i]["order"]!=b[i]["order"] or
           a[i]["upstream"]!=b[i]["upstream"] or a[i]["seed"]!=b[i]["seed"] for i in a):
        return "次序、原版首检或输入条件不同"
    sign = difference([b[i]["wall_ns"]-a[i]["wall_ns"] for i in sorted(a)])
    if sign<0:
        return "完整路径更慢"
    if not sign:
        return "墙钟差在配对 SD 内"
    cohort = list(a.values())
    elsewhere = bool(attribution) and not (cohort[0].get("size")==128 and cohort[0].get("delay")=="uniform")
    if elsewhere:
        cohort = list(attribution)
        if (len(cohort)!=3 or {r["round"] for r in cohort}!={1,2,3} or not all(r["eligible"] for r in cohort)
                or not all(r.get("elf") and r["elf"]==full[0].get("elf") for r in cohort)):
            return "完整路径更快，消融归因待测"
    mechanisms = set.intersection(*(set(r.get("disabled_wall",{})) for r in cohort))
    if (mechanisms!={"no-wait","no-context","no-model"} or not
            any(difference([r["disabled_wall"][m]-r["wall_ns"] for r in cohort])>0 for m in mechanisms)):
        return "完整路径更快，消融归因待测"
    return "完整路径更快，归因取同内核 128 并发加时延组" if elsewhere else "完整路径更快且有同批消融归因"


def task_calls(group, pending):
    counts, jobs, unknown = Counter(), Counter(), set()
    for row in group:
        order = Counter(row.get("order",[]))
        jobs.update(order)
        for task in order:
            n = row.get("calls_by_task",{}).get(task)
            if n is None:
                unknown.add(task)
            else:
                counts[task] += n
    return " / ".join(pending if t in unknown else f"{counts[t]}/{jobs[t]}" for t in SUITE if t in jobs) or pending


def call_table(cells):
    lines = ["", "## 逐题的角色与工具调用", "",
             "每份固定提供方回复计一次模型调用。角色和工具分列同一组调用。无工具包括路由决策及最终答复。累计所选试次的调用，分母为该题实际会话数。", "",
             "| 时延 | 并发 | 路径及配置 | 题目 | 份数 | 模型调用 | 按角色（次） | 按工具（次） |", "|---|---:|---|---|---:|---:|---|---|"]
    groups = defaultdict(list)
    for row in cells:
        side = "/".join(row[k] for k in ("cli","scheduler","interpreter")) if row["side"]=="linux" else row["side"]
        for task, n in Counter(row.get("order",[])).items():
            groups[row["delay"],row["size"],side,task].append((row,n))
    for (delay,size,side,task), attempts in sorted(groups.items()):
        jobs = sum(n for _,n in attempts)
        totals = [r.get("calls_by_task",{}).get(task) for r,_ in attempts]
        total = sum(totals) if None not in totals else "未登记"
        details = [r.get("call_details",{}).get(task) for r,_ in attempts]
        roles, tools = Counter(), Counter()
        if all(d is not None for d in details):
            for records in details:
                for c in records:
                    roles[c["role"]] += c["calls"]
                    tools[c["tool"]] += c["calls"]
        def cell(counts):
            return "、".join(f"{k} {n}" for k,n in sorted(counts.items())) or ("0" if total == 0 else "未登记")
        lines.append(f"| {delay} | {size} | {side} | {task} | {jobs} | {total} | {cell(roles)} | {cell(tools)} |")
    return lines


def report(data, paths):
    md = ["# Terminal-Bench 原四题端到端对照","",
          "墙钟单位为秒，列正式轮次中位数与样本 SD、实测轮数及原版首检通过数。每个单题单独对照，多会话按种子 17 的任务次序核对。",
          "直接参考在客户机内执行固定程序且模型调用为零，两个时延条件共用实测批次。收益判定取完整网关路径和两个 Linux 配置。","",
          "| 时延 | 并发 | 题目 | CLI | 零模型调用的直接参考 | 完整网关 | Linux 原生 | Linux 双扩展 | 原生 / 双扩展判定 |",
          "|---|---:|---|---|---|---|---|---|---|"]
    call_md = ["","## 每题模型调用","",
               "各项为累计模型调用数/任务份数，混排依次为 "+", ".join(SUITE)+"。缺数时列出补采批次。","",
               "| 时延 | 并发 | 题目 | CLI | 直接参考 | 完整网关 | Linux 原生 | Linux 双扩展 |","|---|---:|---|---|---|---|---|---|"]
    outcomes = []
    cells = [r for r in data if r.get("size") and not r["status"].startswith("EARLIER")]
    attribution = [r for r in cells if r["side"]=="full" and r["size"]==128 and r["delay"]=="uniform"] if isinstance(paths.get("full"),list) else []
    for delay in DELAYS:
        for size in SIZES:
            for title in (SUITE if size==1 else (MIX,)):
                group = [r for r in cells if r["size"]==size and r["title"]==title]
                ref = [r for r in group if r["side"]=="direct"]
                current = [r for r in group if r["side"]=="full" and r["delay"]==delay]
                for cli in ("codex","claude"):
                    base = [[r for r in group if r["side"]=="linux" and r["delay"]==delay and r["cli"]==cli and
                             (r["scheduler"],r["interpreter"])==mode] for mode in MODES[:2]]
                    pairs = [compare(current, b, attribution) for b in base]
                    outcomes.extend(pairs)
                    prefix = [delay,str(size),title,cli]
                    linux_batch = f"待取数 Linux {cli} {size}/{delay}"
                    pending = ("待取数 direct", f"待取数 gateway-{size}-{delay}", linux_batch+" 原生", linux_batch+" 双扩展")
                    columns = list(zip((ref, current, *base), pending))
                    values = [measured_cell(g, label) for g, label in columns]
                    if current and all(r["transport"]=="historical" for r in current):
                        values[1] += " 历史，缺 D44"
                    md.append("| "+" | ".join(prefix+values+[" / ".join(pairs)])+" |")
                    call_md.append("| "+" | ".join(prefix+[task_calls(g, label) for g, label in columns])+" |")
    md += call_md+["","[逐轮 CSV](D42-TRIALS.csv) 包含四种 Linux 配置、原版首检与参照答卷、墙钟、任务 p99、吞吐、宿主 CPU 纳秒、RSS 字节、客户机内存及模型用量。空值表示未提供。Linux 任务 p99 取通过检查的会话，墙钟取整批窗口。",
                   "", "## 采集目录",""]
    md.extend(f"- {k}　`{v}`" for k,v in paths.items())
    markers = [r for r in data if not r.get("size")]
    md.extend(call_table(cells))
    if markers:
        md += ["","| 时延 | 轮次 | 采集进度 | 来源 |","|---|---|---|---|"]
        md.extend(f"| {r['delay']} | {r['round']} | {r['reason']} | `{r['source']}` |" for r in markers)
    return "\n".join(md)+"\n", outcomes


def artifacts(paths):
    data = collect(paths)
    markdown, outcomes = report(data,paths)
    return {"D42-COMPARISON.md":markdown,"D42-TRIALS.csv":csv_text(data,FIELDS)},outcomes


def main(argv):
    from benchmarks.core import ROOT
    from benchmarks.artifacts import save_text
    from benchmarks.worktree import worktrees
    defaults = sources(ROOT,worktrees())
    parser = argparse.ArgumentParser(description=__doc__)
    for name, path in defaults.items():
        parser.add_argument("--"+name,type=Path,default=path)
    parser.add_argument("--out",type=Path,required=True)
    args = parser.parse_args(argv)
    files, outcomes = artifacts({name:getattr(args,name).resolve() for name in defaults})
    for name, content in files.items():
        save_text(args.out/name,content)
    print(dict(Counter(outcomes)))
    return 0
