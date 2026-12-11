"""Pair one frozen E2 task on each backend and charge every upstream attempt to its trial."""
import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys

from benchmarks.artifacts import digest_file
from experiments.registration import load_freeze
from .eligibility import task_cohort
from .file_plan import canonical, digest
from .proxy import BudgetExhausted
from .record_budget import RecordingBudget
from .stage_terminal import registered_points


def register(database, deployment, tasks):
    """Use the original provider stop and reservation sequence across both phases."""
    if not database.is_file():
        raise ValueError("the original recording/quality ledger is required")
    with closing(sqlite3.connect(database)) as db, db:
        db.execute("BEGIN IMMEDIATE")
        if db.execute("SELECT 1 FROM provider_stop").fetchone():
            raise BudgetExhausted("campaign stopped after a provider billing or quota error")
        db.execute("CREATE TABLE IF NOT EXISTS e2 (id INTEGER PRIMARY KEY CHECK(id=1), deployment TEXT NOT NULL, tasks TEXT NOT NULL)")
        db.execute("CREATE TABLE IF NOT EXISTS e2_trials (task TEXT NOT NULL, side TEXT NOT NULL, directory TEXT NOT NULL, PRIMARY KEY(task,side))")
        data = deployment, json.dumps(sorted(tasks))
        db.execute("INSERT OR IGNORE INTO e2 VALUES (1,?,?)", data)
        if db.execute("SELECT deployment,tasks FROM e2 WHERE id=1").fetchone() != data:
            raise ValueError("a different E2 deployment is registered on this ledger")


class QualityBudget:
    phase = "quality"
    stop = RecordingBudget.stop

    def __init__(self, database, task, side, deployment):
        with closing(sqlite3.connect(database)) as db:
            row = db.execute("SELECT tasks FROM e2 WHERE id=1 AND deployment=?", (deployment,)).fetchone()
        if not row or task not in json.loads(row[0]) or side not in ("linux", "wagent"):
            raise ValueError("quality trial is outside the frozen E2 deployment")
        self.database, self.task, self.quality_side = database, task, side
        self.limit = 180 * len(json.loads(row[0]))
        self.cohort_sha256 = digest(canonical(task_cohort(task)))
        self.directory = None

    def claim_quality_trial(self, directory):
        with closing(sqlite3.connect(self.database)) as db, db:
            db.execute("BEGIN IMMEDIATE")
            if db.execute("SELECT 1 FROM provider_stop").fetchone():
                raise BudgetExhausted("campaign stopped after a provider billing or quota error")
            try:
                db.execute("INSERT INTO e2_trials VALUES (?,?,?)", (self.task, self.quality_side, str(directory.resolve())))
            except sqlite3.IntegrityError as exc:
                raise BudgetExhausted("this E2 task and side already started") from exc
        self.directory = directory.resolve()

    def reserve(self):
        if self.directory is None:
            raise BudgetExhausted("E2 trial has not claimed its slot")
        side = "e2-" + self.quality_side
        try:
            with closing(sqlite3.connect(self.database)) as db, db:
                db.execute("BEGIN IMMEDIATE")
                if db.execute("SELECT 1 FROM provider_stop").fetchone():
                    raise BudgetExhausted("campaign stopped after a provider billing or quota error")
                count, = db.execute("SELECT count(*) FROM attempts WHERE task=? AND quality_side=?", (self.task, side)).fetchone()
                if count >= 90:
                    raise BudgetExhausted("E2 per-trial limit of 90 reached")
                return db.execute("INSERT INTO attempts(task,quality_side) VALUES (?,?)", (self.task, side)).lastrowid
        except sqlite3.Error as exc:
            raise OSError("could not reserve formal quality budget") from exc


def main():
    os.umask(0o077)
    p = argparse.ArgumentParser(description=__doc__)
    for key in ("freeze","config","cache","pack","budget-db","out"):
        p.add_argument("--" + key, type=Path, required=key in ("freeze","out"))
    p.add_argument("--sha256", required=True, help="digest of the frozen second-stage deployment")
    p.add_argument("--plan", action="store_true")
    args = p.parse_args()
    load_freeze(args)
    points, _ = registered_points(args.terminal_inputs, dict(modes=["A"], sources=["recorded","reference_solution"]), False)
    plan = []
    for i, (task, source, _, bundle, sha, volume) in enumerate(sorted(points)):
        task_cohort(task)
        for side in (("linux","wagent") if i % 2 == 0 else ("wagent","linux")):
            plan.append(dict(task=task, side=side, bundle=str(bundle), sha256=sha, volume=str(volume) if volume else None))
    args.out.mkdir(parents=True,mode=0o700,exist_ok=True)
    if args.out.stat().st_mode & 0o077:
        p.error("the quality output directory must be private")
    registration = args.out / "schedule.json"
    schedule = dict(deployment=args.sha256, tasks=len(points), trials=plan, max_calls_per_trial=90)
    if registration.exists() and json.loads(registration.read_bytes()) != schedule:
        p.error("the output directory contains a different quality schedule")
    if not registration.exists():
        registration.write_bytes(canonical(schedule))
    if args.plan:
        print(f"{len(points)} tasks, {len(plan)} trials, at most {90*len(plan)} upstream calls")
        return
    if not all((args.config,args.cache,args.pack,args.budget_db)):
        p.error("execution requires --config, --cache, --pack and --budget-db")
    register(args.budget_db,args.sha256,[row[0] for row in points])
    results = []
    for row in plan:
        side, task = row["side"], row["task"]
        folder = args.out/task/side
        result_file = folder/"quality.json"
        if not result_file.is_file():
            with closing(sqlite3.connect(args.budget_db)) as db:
                if db.execute("SELECT 1 FROM provider_stop").fetchone():
                    raise BudgetExhausted("campaign stopped after a provider billing or quota error")
                if db.execute("SELECT 1 FROM e2_trials WHERE task=? AND side=?",(task, side)).fetchone():
                    raise ValueError(f"{task}/{side}: original quality receipt needs recovery")
            common = ["--config",args.config,"--cache",args.cache,"--budget-db",args.budget_db,
                      "--e2-deployment",args.sha256,"--out",folder]
            if row["volume"]:
                common.extend(["--tool-volume",row["volume"]])
            if side == "linux":
                cmd = ["q1.record_trial","--quality","--task",task,"--pack",args.pack,"--kernel",args.probe_kernel]
            else:
                cmd = ["q1.quality_trial","--bundle",row["bundle"],"--sha256",row["sha256"],"--kernel",args.paper_kernel]
            folder.parent.mkdir(mode=0o700,parents=True,exist_ok=True)
            with (folder.parent/(side+".log")).open("ab") as stream:
                subprocess.run([sys.executable,"-Bm",*cmd,*common],stdout=stream,stderr=subprocess.STDOUT)
        if not result_file.is_file():
            raise ValueError(f"{task}/{side}: missing quality receipt")
        r = json.loads(result_file.read_bytes())
        with closing(sqlite3.connect(args.budget_db)) as db:
            claim = db.execute("SELECT directory FROM e2_trials WHERE task=? AND side=?",(task,side)).fetchone()
            calls, = db.execute("SELECT count(*) FROM attempts WHERE task=? AND quality_side=?",(task,"e2-"+side)).fetchone()
        if not claim or Path(claim[0]) != folder.resolve() or (r["task"],r["side"],r["attempts"]) != (task,side,calls):
            raise ValueError(f"{task}/{side}: quality receipt differs from the charged trial")
        provider_error = any(code != "200" and count for code,count in r["http_statuses"].items()) or r.get("provider_error",False)
        results.append(dict(task=task, side=side, attempts=r["attempts"], http_statuses=r["http_statuses"], usage=r["usage"],
                            original=r["original"], mechanisms=r["mechanisms"], receipt_sha256=digest_file(result_file),
                            provider_error=bool(provider_error), included=calls>0 and not provider_error))
        pending = args.out/"results.tmp"
        pending.write_bytes(canonical(results))
        pending.replace(args.out/"results.json")
    pairs = {}
    for r in results:
        pairs.setdefault(r["task"],{})[r["side"]] = r
    included = [v for v in pairs.values() if all(r["included"] for r in v.values())]
    outcome = dict(paired=len(included), excluded=sorted(k for k,v in pairs.items() if not all(r["included"] for r in v.values())),
                   passed={s:sum(bool(v[s]["original"]["passed"]) for v in included) for s in ("linux","wagent")},
                   discordant=sorted(v["linux"]["task"] for v in included if v["linux"]["original"]["passed"] != v["wagent"]["original"]["passed"]))
    (args.out/"paired.json").write_bytes(canonical(outcome))


if __name__ == "__main__":
    main()
