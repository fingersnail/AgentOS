"""Evidence for resident identity cost at the same measured population."""
import argparse
from pathlib import Path
from statistics import median, stdev

from q1.metrics import read
from benchmarks.artifacts import optional_csv_rows as rows

COUNT = 1024
WAKE_ERRORS = ("missed_wakes","false_wakes","duplicate_wakes","excess_wakes")


def fmt(value):
    return f"{float(value):,.5g}" if value is not None else "未提供"


def sources(repo, trees):
    local = repo/"tests/results/closeout"
    external = next((tree/"tests/results/t0155" for tree in trees if tree.name=="base"), None)
    return local/"sleep", [p for p in (local/"waiting",external) if p is not None]


def native(root):
    paths = [root] if root.is_file() else sorted(root.glob("*/run.json"))
    if (root/"run.json").is_file():
        paths.append(root/"run.json")
    for p in paths:
        run = read(p)
        for point in run.get("points",[]):
            if point["experiment"]!="q2-agents" or point["params"]["agents"]!=COUNT or point["variant"]!="full":
                continue
            trials = [*point.get("retries",[]),*point.get("trials",[])]
            for t in trials or [{}]:
                m = t.get("metrics",{})
                ram = m.get("ram_bytes_per_agent",[])
                exact = all(m.get(key) and all(v==0 for v in m[key]) for key in WAKE_ERRORS)
                yield dict(side="guest",size=COUNT,observed=COUNT if ram else None,trial=t.get("trial"),
                           sample=median(ram) if ram else None,exact=exact, status=point["status"],
                           reason=point.get("reason",""),source=p, commit=run.get("host",{}).get("kernel_commit"))


def waiting(roots):
    paths = set()
    for root in roots:
        if root.is_file():
            paths.add(root.resolve())
        elif root.is_dir():
            paths.update(p.resolve() for p in root.rglob("waiting-cli.csv"))
    for p in sorted(paths):
        for r in rows(p):
            if r.get("cli") not in ("claude","codex") or not r.get("size") or r.get("status")=="SKIP":
                continue
            n = int(r["size"])
            count = int(r["lanes"]) if r.get("lanes") else None
            def per_identity(metric):
                return float(r[metric])/count if r.get(metric) and count and r.get("status")=="MEASURED" else None
            yield dict(side=r["cli"],size=n,observed=count,trial=r.get("trial") or 1,
                       rss=per_identity("rss_bytes"),pss=per_identity("pss_bytes"),lower=per_identity("pss_lower_bound_bytes"),status=r["status"],
                       reason=r.get("reason",""),source=p)


def describe(values):
    if not values:
        return "待测"
    sd = fmt(stdev(values)) if len(values)>1 else "待测"
    return f"{fmt(median(values))} B，SD {sd} B，n={len(values)}"


def evaluate(guests, linux, trace_exact):
    result = {}
    target = [r for r in guests if r["observed"]==COUNT and r["sample"] is not None]
    native_values = [r["sample"] for r in target]
    for cli in ("codex","claude"):
        cohort = [r for r in linux if r["side"]==cli and r["size"]==COUNT]
        held = [r for r in cohort if r["status"]=="MEASURED" and r["observed"]==COUNT]
        rss = [r["rss"] for r in held if r["rss"] is not None]
        pss = [r["pss"] for r in held if r["pss"] is not None]
        bounds = [r["pss"] if r["pss"] is not None else r.get("lower") for r in held]
        bounds = [v for v in bounds if v is not None]
        decision = "待测"
        if (len(guests)==len(native_values)>=3 and len(cohort)==len(bounds)>=3
                and all(r["status"]=="PASS" and r["exact"] for r in target) and trace_exact):
            delta = median(bounds)-median(native_values)
            noise = max(stdev(bounds),stdev(native_values))
            if delta>noise:
                decision = "支持"
            elif len(pss)==len(bounds):
                decision = "不支持" if delta< -noise else "差值在 SD 内"
        elif native_values and rss and not pss:
            decision = "已测 RSS，共享页分摊待测"
        proportional = describe(pss) if len(pss)==len(bounds) else "可读进程下界 "+describe(bounds)
        result[cli] = (describe(native_values),describe(rss),proportional,decision)
    return result


def wake_source(repo, formal):
    current = repo/"tests/results/closeout/wakes/receipt.json"
    return current if current.is_file() else formal/"2-quality.csv"


def trace_verified(quality):
    if quality.suffix==".json":
        receipt = read(quality,{})
        s = receipt.get("counts",{})
        return (receipt.get("status")=="PASS" and s.get("expected")==s.get("verified")==6
                and s.get("planned_turns")==s.get("observed")==11 and all(s.get(k)==0 for k in ("wrong","missed","duplicate","unexpected")))
    raw = [r for r in rows(quality) if r.get("condition")=="wake-check.json"]
    good = {r["metric"]:r["value"] for r in raw if r.get("status")=="PASS"}
    keys = ("wrong","missed","duplicate","unexpected")
    return (good.get("expected")==good.get("verified")=="6" and good.get("planned_turns")==good.get("observed")=="11"
            and all(good.get(k)=="0" for k in keys))


def artifact(sleep, waiting_roots, quality):
    guests, linux = list(native(sleep)),list(waiting(waiting_roots))
    exact = trace_verified(quality)
    values = evaluate(guests,linux,exact)
    md = ["# 1,024 个休眠身份与同时等待模型的 CLI","",
          "客户机采用睡眠记录中实测的登记身份数，取注册前后 RAM 增量除以身份数。Linux 阻住所有会话的模型请求，再采样整棵 CLI 进程树。RSS 加总重复计共享页，PSS 按共享比例分摊。单位均为字节/身份。","",
          "| 同时等待的 CLI | 客户机 RAM 增量/身份 | Linux RSS/CLI | Linux PSS/CLI | 同规模判定 |","|---|---:|---:|---:|---|"]
    for cli, result in values.items():
        md.append("| "+" | ".join((cli,*result))+" |")
    md.extend(["",f"G024/G045 逐条唤醒核对{'通过' if exact else '待补'}。各侧至少三次正式观测，列中位数与样本 SD。两侧内存差须超过两侧 SD 的较大者，另需本次客户机事件逐条核对通过。","",
               "## 试次与来源","","| 系统 | 目标 / 观测身份 | 轮次 | B/身份 | 状态与缺项 | 结果文件 |","|---|---:|---:|---|---|---|"])
    for r in [*guests,*linux]:
        value = fmt(r.get("sample")) if r["side"]=="guest" else f"RSS {fmt(r['rss'])} / PSS {fmt(r['pss'])} / 下界 {fmt(r['lower'])}"
        status = (r["status"]+" "+r.get("reason","")).replace("|","/")
        md.append(f"| {r['side']} | {r['size']} / {r['observed'] if r['observed'] is not None else '未知'} | {r['trial']} | {value} | {status} | `{r['source']}` |")
    if not guests or not any(r["size"]==COUNT for r in linux):
        md.append("\n尚缺 1,024 档的实测输入，未取得的组显示待测。")
    md.extend(["","进程树只有部分 PSS 可读时，仅使用可读进程之和作下界。下界已超过客户机占用及试次离散范围时可支持方向性判定。",f"客户机输入目录　`{sleep}`。","",
               "Linux 输入目录　"+"、".join(f"`{p}`" for p in waiting_roots)+"。",
               "",f"真实记录核对来源　`{quality}`。"])
    return "\n".join(md)+"\n",values


def main(argv):
    from benchmarks.core import ROOT
    from benchmarks.artifacts import save_text
    from benchmarks.worktree import worktrees
    sleep, roots = sources(ROOT,worktrees())
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--sleep",type=Path,default=sleep)
    p.add_argument("--waiting",type=Path,action="append",help="waiting-cli.csv or a collection root")
    p.add_argument("--quality",type=Path,default=wake_source(ROOT,ROOT/"tests/results/reports/m7-formal"))
    p.add_argument("--out",type=Path,required=True)
    a = p.parse_args(argv)
    md,values = artifact(a.sleep,a.waiting or roots,a.quality)
    save_text(a.out/"IDENTITY.md",md)
    for cli, row in values.items():
        print(cli,*row)
    return 0
