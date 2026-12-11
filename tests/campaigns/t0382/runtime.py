"""Launch and check one Linux asyncio E3 arm using the native trace provider."""
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile

from baselines.q1_cli import namespace
from baselines.q1_relay import outside
from baselines.trace_cli import releases
from q1.proxy import Recorder, serving
from q1.trace import check_wakes
from q1.trace_model import TraceModel, model_slots
from q1.trace_run import model_score
from q1_trace import write


def config(plan, model):
    arrivals = releases(plan)
    keys = [(a[1], a[2]) for a in arrivals]
    if len(keys) != len(model.turns) or set(keys) != model.turns.keys():
        raise ValueError("arrivals must cover all planned turns exactly once")
    owners, unknown = [], set()
    for c in plan["copies"]:
        group = plan["groups"][c["template"]]
        owners.extend([c["instance"], a["agent_id"]] for a in group["agents"])
        unknown.update((c["instance"], m["message_id"]) for m in group["messages"]
                       if m.get("sender_agent_id") or m.get("sender_kind") == "agent")
    return dict(arrivals=arrivals, owners=owners, effects=[model.effects[k] for k in keys],
                dependencies=["step" if step else "sender_turn" if source else
                              "unknown_sender_turn" if (scope,msg) in unknown else "none"
                              for _,scope,_,_,msg,step,source in arrivals],
                boundaries=[[p.get("at_ms") for p in model_slots(model.turns[k], True)[1:]]+[None] for k in keys])


def run(plan, directory, timeout):
    directory = Path(directory).resolve()
    here = Path(__file__).resolve().parent
    model = TraceModel(plan, cli_sessions=True)
    with tempfile.TemporaryDirectory(prefix="e3-async-") as temp, serving(Recorder(directory/"model", model)) as proxy:
        base = Path(temp)
        sockets, work = base/"sockets", base/"work"
        sockets.mkdir()
        work.mkdir()
        write(base/"plan.json", config(plan, model))
        # Match the Q1 recorder backlog at both hops of the 128-connection pool.
        backlog = 256
        args = namespace(work, sockets, directory, [], trace_lanes=True)
        args.extend(["--ro-bind", str(base/"plan.json"), "/driver/plan.json",
                     "--ro-bind", str(here/"worker.py"), "/driver/worker.py",
                     "--ro-bind", str(here.parents[1]/"baselines/trace_cli_effect.py"), "/opt/q1/q1_effect.py",
                     "python3", "-B", "/driver/relay.py", "--trace-lanes", "--backlog", str(backlog), str(proxy.port),
                     "python3", "-B", "/driver/account.py", "/measure/usage.json",
                     "python3", "-B", "/driver/worker.py", str(proxy.port)])
        with outside(sockets, [proxy.port], backlog=backlog), (directory/"linux.log").open("x") as log:
            proc = subprocess.Popen(args, stdout=log, stderr=log, start_new_session=True)
            try:
                code = proc.wait(timeout=timeout)
            except BaseException:
                if proc.poll() is None:
                    os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
                raise
            if code:
                raise RuntimeError(f"asyncio worker exited {code}, see {directory/'linux.log'}")
    def lines(name):
        return [json.loads(line) for line in (directory/name).read_text().splitlines()]
    result = json.loads((directory/"linux-summary.json").read_bytes())
    rows = lines("wakes.jsonl")
    finished = lines("finished.jsonl")
    ends = {(r["instance"], r["turn_id"]): r for r in finished}
    if len(ends) != len(finished) or result["completed_turns"] != len(rows):
        raise ValueError("inconsistent completion count")
    for row in rows:
        end = ends.pop((row["instance"], row["turn_id"]))
        if row["published_ns"] != end["delivered"] or end["finished"] < row["step_ns"]:
            raise ValueError("inconsistent finish timestamp")
        row["turn_elapsed_ns"] = end["finished"] - end["delivered"]
    if ends:
        raise ValueError("unexpected turn completions")
    wake = check_wakes(plan, rows)
    calls = model_score(plan, proxy.calls)
    write(directory/"wake-check.json", wake)
    write(directory/"model-check.json", calls)
    failed = any(wake[k] for k in ("missed","duplicate","wrong","unexpected","invalid_wakes")) or any(
        calls[k] for k in ("missing","duplicate","wrong"))
    return dict(status="FAIL" if failed else "PASS", reason="see wake and model checks" if failed else "",
                model=calls, cli="asyncio", **result), rows
