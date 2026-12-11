"""Reduce a new task's syscall trace to numbers before its private directory is removed."""
from collections import Counter
from decimal import Decimal
from pathlib import Path
import re

CALL = re.compile(r"^(\d+\.\d+) (execve|read|write)\((.*)\)\s+=\s+(-?\d+).*<(\d+\.\d+)>$")
FILE = re.compile(r"^\d+<([^>]*)>")
INTERPRETER = re.compile(r"(?:python(?:[23](?:\.\d+)*)?|bash|dash|sh|node|perl|ruby)$")


def reduce_trace(prefix,work,windows):
    totals = Counter()
    work = str(work.resolve())+"/"
    samples = [dict(step=i+1,**window,exec_count=0,execve_ns=0,interpreter_execs=0,
                    prior_read_bytes=0,prior_read_ns=0,prior_reads=0) for i,window in enumerate(windows)]
    events = []
    for log in prefix.parent.glob(prefix.name+".*"):
        with log.open(errors="replace") as lines:
            for line in lines:
                match = CALL.match(line.rstrip())
                if not match:
                    continue
                at,call,args,result,duration = match.groups()
                if int(result)<0:
                    continue
                ns = int(Decimal(duration)*10**9)
                totals[call+"_count"] += 1
                totals[call+"_ns"] += ns
                stamp = int(Decimal(at)*10**9)
                owners = [s for s in samples if s["start_utc_ns"]<=stamp<=s["end_utc_ns"]]
                if len(owners)!=1:
                    totals["unassigned_calls"] += 1
                    continue
                row, = owners
                if call=="execve":
                    row["exec_count"] += 1
                    row["execve_ns"] += ns
                    binary = re.match(r'^"([^"]+)"',args)
                    if binary and INTERPRETER.fullmatch(Path(binary[1]).name):
                        row["interpreter_execs"] += 1
                else:
                    fd = FILE.match(args)
                    if fd and fd[1].startswith(work) and int(result)>0:
                        events.append((stamp,call,fd[1],row["step"],int(result),ns))
    producer = {}
    for at,call,file,step,n,ns in sorted(events):
        if call=="write":
            producer[file] = step
        elif file in producer and producer[file]<step:
            row = samples[step-1]
            row["prior_reads"] += 1
            row["prior_read_bytes"] += n
            row["prior_read_ns"] += ns
    return dict(steps=samples,totals=dict(totals),scope="successful syscalls from this CLI and descendants")
