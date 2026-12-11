"""Summarize one complete, de-identified observation window of real CLI sessions."""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
from statistics import median

from q1_trace import write

KINDS = ("command","dependency","file","interface")


def summarize(path):
    raw = path.read_bytes()
    data = json.loads(raw)
    if (not isinstance(data,dict) or data.get("kind")!="real-cli" or data.get("complete") is not True
            or not all(isinstance(data.get(k),str) and data[k].strip() for k in ("source","window"))):
        raise ValueError("expected the source and complete observation window of a real CLI cohort")
    sessions = data.get("sessions")
    if not isinstance(sessions,list):
        raise ValueError("expected one row per observed CLI session")
    ids = set()
    steps, generated, affected, restores = [],[],0,[]
    missing = dict.fromkeys(KINDS,0)
    def count(n):
        if type(n) is not int or n<0:
            raise ValueError("each annotated count must be a nonnegative integer")
        return n
    for s in sessions:
        if not isinstance(s,dict) or not isinstance(s.get("missing"),dict) or set(s["missing"])!=set(KINDS):
            raise ValueError("expected counts for command, dependency, file and interface in every session")
        key = (s.get("cli"),s.get("id"))
        if not all(isinstance(v,str) and v.strip() for v in key) or key in ids:
            raise ValueError("expected distinct CLI/session identifiers")
        ids.add(key)
        total, code = count(s.get("steps")),count(s.get("generated_steps"))
        misses = {k:count(s["missing"][k]) for k in KINDS}
        failures = sum(misses.values())
        if max(code,failures)>total:
            raise ValueError("generated or failed steps exceed the number of attempted steps")
        for k,n in misses.items():
            missing[k] += n
        steps.append(total)
        generated.append(code)
        affected += failures>0
        samples = s.get("recovery_ns",[])
        if not isinstance(samples,list) or len(samples)>failures:
            raise ValueError("expected at most one observed recovery duration per missing step")
        restores.extend(count(n) for n in samples)
    if not steps or not sum(steps):
        raise ValueError("window has no observed tool steps")
    return dict(source=data["source"],window=data["window"],sha256=hashlib.sha256(raw).hexdigest(),
                sessions=len(steps),steps=sum(steps),generated_steps=sum(generated),median_steps=median(steps),
                median_generated_steps=median(generated),step_distribution=dict(sorted(Counter(steps).items())),
                generated_step_distribution=dict(sorted(Counter(generated).items())),affected_sessions=affected,missing=missing,
                recovery_samples=len(restores),recovery_median_ns=median(restores) if restores else None)


def main(argv):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--source",required=True,type=Path)
    p.add_argument("--out",required=True,type=Path)
    a = p.parse_args(argv)
    try:
        result = summarize(a.source)
    except (OSError,ValueError) as exc:
        p.error(str(exc))
    write(a.out/"real-sessions.json",result)
    print(result["sessions"],"sessions,",result["steps"],"attempted tool steps")
    return 0
