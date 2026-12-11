"""Persistent Q380 limits for the recording and two quality trials."""
from contextlib import closing
import sqlite3

from .eligibility import approved_cohort, task_cohort
from .file_plan import canonical, digest
from .proxy import BudgetExhausted

D75_TASKS = frozenset(("cancel-async-tasks", "chem-property-targeting", "classifier-debug",
                       "puzzle-solver", "rare-mineral-allocation", "vimscript-vim-quine"))


class RecordingBudget:
    def __init__(self, database, task, limit=None, *, quality_side=None, cohort_path=None):
        cohort = approved_cohort(cohort_path) if cohort_path is not None else task_cohort(task)
        if task not in {row["task"] for row in cohort["tasks"]}:
            raise ValueError(f"{task} is outside the approved recording cohort")
        if quality_side not in (None, "linux", "wagent"):
            raise ValueError("quality side must be linux or wagent")
        self.quality_side = quality_side
        self.d75_slot = None
        self.phase = "quality" if quality_side else "recording"
        self.cohort_sha256 = digest(canonical(cohort))
        limits = cohort["call_limits"]
        self.total_limit = limits["total"]
        self.trial_limit = cohort["max_calls_per_trial"]
        maximum = limits[self.phase]
        limit = maximum if limit is None else limit
        if not 1 <= limit <= maximum:
            raise ValueError(f"{self.phase} budget must be between 1 and {maximum} upstream requests")
        self.database, self.task, self.limit = database, task, limit
        table = "quality_campaign" if quality_side else "campaign"
        with closing(sqlite3.connect(database)) as db, db:
            db.execute("BEGIN IMMEDIATE")
            db.execute(f"CREATE TABLE IF NOT EXISTS {table} (id INTEGER PRIMARY KEY CHECK(id=1), cap INTEGER NOT NULL)")
            db.execute("CREATE TABLE IF NOT EXISTS attempts (id INTEGER PRIMARY KEY, task TEXT NOT NULL, quality_side TEXT)")
            db.execute("CREATE TABLE IF NOT EXISTS provider_stop (id INTEGER PRIMARY KEY CHECK(id=1), "
                       "reservation INTEGER NOT NULL, http_status INTEGER NOT NULL)")
            if "quality_side" not in {col[1] for col in db.execute("PRAGMA table_info(attempts)")}:
                db.execute("ALTER TABLE attempts ADD COLUMN quality_side TEXT")
            # Rows without a role represent recordings. Preserve their reservations when applying the cap.
            db.execute(f"UPDATE {table} SET cap=? WHERE cap>?", (maximum, maximum))
            db.execute(f"INSERT OR IGNORE INTO {table} VALUES (1, ?)", (limit,))
            if db.execute(f"SELECT cap FROM {table} WHERE id=1").fetchone()[0] != limit:
                raise ValueError("the existing campaign has a different approved budget")

    def claim_quality_trial(self, directory):
        """Claim this side before boot. A failed or interrupted trial stays claimed."""
        if not self.quality_side:
            raise ValueError("a quality trial requires a side")
        with closing(sqlite3.connect(self.database)) as db, db:
            db.execute("BEGIN IMMEDIATE")
            if db.execute("SELECT 1 FROM provider_stop").fetchone():
                raise BudgetExhausted("campaign stopped after a provider billing or quota error")
            db.execute("CREATE TABLE IF NOT EXISTS quality_trials "
                       "(side TEXT PRIMARY KEY, task TEXT NOT NULL, directory TEXT NOT NULL)")
            if (db.execute("SELECT 1 FROM attempts WHERE quality_side=?", (self.quality_side,)).fetchone()
                    or db.execute("SELECT 1 FROM quality_trials WHERE side=?", (self.quality_side,)).fetchone()):
                raise BudgetExhausted(f"{self.quality_side} quality trial already started")
            db.execute("INSERT INTO quality_trials VALUES (?,?,?)",
                       (self.quality_side, self.task, str(directory.resolve())))

    def claim_rerecord(self, slot, directory):
        """Claim one of Q597's two recordings in the original shared ledger."""
        if self.quality_side or self.task not in D75_TASKS or slot not in (1, 2):
            raise ValueError("not a registered D75 recording slot")
        with closing(sqlite3.connect(self.database)) as db, db:
            db.execute("BEGIN IMMEDIATE")
            if db.execute("SELECT 1 FROM provider_stop").fetchone():
                raise BudgetExhausted("campaign stopped after a provider billing or quota error")
            db.execute("CREATE TABLE IF NOT EXISTS d75_trials (task TEXT, slot INTEGER, directory TEXT UNIQUE, "
                       "PRIMARY KEY (task, slot))")
            db.execute("CREATE TABLE IF NOT EXISTS d75_calls (reservation INTEGER PRIMARY KEY, task TEXT, slot INTEGER)")
            if slot == 2 and not db.execute("SELECT 1 FROM d75_trials WHERE task=? AND slot=1", (self.task,)).fetchone():
                raise ValueError("first recording slot was never claimed")
            db.execute("INSERT INTO d75_trials VALUES (?,?,?)", (self.task, slot, str(directory.resolve())))
        self.d75_slot = slot

    def stop(self, reservation, status):
        """Preserve the first provider billing error across tasks, clients and restarts."""
        with closing(sqlite3.connect(self.database)) as db, db:
            db.execute("INSERT OR IGNORE INTO provider_stop VALUES (1, ?, ?)", (reservation, status))

    def reserve(self):
        # A committed reservation survives a crash or a failed upstream response.
        try:
            with closing(sqlite3.connect(self.database)) as db, db:
                db.execute("BEGIN IMMEDIATE")
                if db.execute("SELECT 1 FROM provider_stop").fetchone():
                    raise BudgetExhausted("campaign stopped after a provider billing or quota error")
                # E2 and its rehearsals share the reservation sequence and provider stop.
                # Apply these caps to the recording pool and its two quality slots.
                recordings, quality = db.execute(
                    "SELECT count(CASE WHEN quality_side IS NULL THEN 1 END), "
                    "count(CASE WHEN quality_side IN ('linux','wagent') THEN 1 END) FROM attempts"
                ).fetchone()
                if self.quality_side:
                    used = quality
                    task, trial = db.execute("SELECT min(task), count(*) FROM attempts WHERE quality_side=?",
                                             (self.quality_side,)).fetchone()
                    if trial and task != self.task:
                        raise BudgetExhausted(f"{self.quality_side} quality trial already reserved for {task}")
                else:
                    used = recordings
                    if self.d75_slot is None:
                        trial, = db.execute("SELECT count(*) FROM attempts WHERE quality_side IS NULL AND task=?",
                                            (self.task,)).fetchone()
                    else:
                        trial, = db.execute("SELECT count(*) FROM d75_calls WHERE task=? AND slot=?",
                                            (self.task, self.d75_slot)).fetchone()
                if recordings + quality >= self.total_limit or used >= self.limit or trial >= self.trial_limit:
                    raise BudgetExhausted(f"upstream {self.phase} budget exhausted")
                reservation = db.execute("INSERT INTO attempts(task, quality_side) VALUES (?, ?)",
                                         (self.task, self.quality_side)).lastrowid
                if self.d75_slot is not None:
                    db.execute("INSERT INTO d75_calls VALUES (?,?,?)", (reservation, self.task, self.d75_slot))
                return reservation
        except sqlite3.Error as exc:
            raise OSError("could not reserve recording budget") from exc
