"""Functional checks for the CLI entry timestamp and client lifetime."""
import asyncio
import json
import os
from pathlib import Path
import resource
import select
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from baselines import trace_cli_worker
from baselines.trace_cli_worker import replay
from baselines.trace_entry import build_entry


class TraceEntryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.entry = build_entry(Path(temp.name) / "trace-entry")

    def test_handshake_closes_before_client_exits(self):
        script = """
import json, os, resource, sys
print(json.dumps([os.getpid(), resource.getrlimit(resource.RLIMIT_NOFILE),
                  os.getenv("Q1_LANE_NOFILE"), sys.stdin.readline().strip()]))
sys.stdout.write("x" * 300000)
"""
        soft = resource.getrlimit(resource.RLIMIT_NOFILE)[0]
        limit = 64 if soft == resource.RLIM_INFINITY else min(64, soft)
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "stdout"
            start = time.monotonic_ns()
            with subprocess.Popen([self.entry, output, sys.executable, "-c", script],
                                  env=dict(os.environ, Q1_LANE_NOFILE=f"{limit}:{limit}"),
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0) as proc:
                try:
                    stamp = int(proc.stdout.readline())
                    self.assertLessEqual(start, stamp)
                    self.assertLessEqual(stamp, time.monotonic_ns())
                    self.assertTrue(select.select([proc.stdout], [], [], 5)[0])
                    self.assertEqual(proc.stdout.read(1), b"")
                    self.assertIsNone(proc.poll())
                    proc.communicate(b"prompt\n", timeout=10)
                finally:
                    if proc.poll() is None:
                        proc.kill()
                self.assertEqual(proc.returncode, 0)
            header, body = output.read_bytes().split(b"\n", 1)
            self.assertEqual(json.loads(header), [proc.pid, [limit, limit], None, "prompt"])
            self.assertEqual(body, b"x" * 300000)

    def test_invalid_lane_limit_fails_before_handshake(self):
        with tempfile.TemporaryDirectory() as tmp:
            proc = subprocess.run([self.entry, Path(tmp)/"out", "true"], capture_output=True,
                                  env=dict(os.environ, Q1_LANE_NOFILE="4:bogus"))
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(proc.stdout, b"")
            self.assertIn(b"Q1_LANE_NOFILE", proc.stderr)

    def test_codex_has_prompt_and_eof_before_dispatcher_resumes(self):
        # A burst can keep the dispatcher launching peers after this client
        # has already reached exec. Hold back its handle until it has read EOF.
        create = asyncio.create_subprocess_exec

        async def delayed_handle(*args, **kwargs):
            proc = await create(*args, **kwargs)
            try:
                await asyncio.wait_for(proc.wait(), timeout=3)
            except BaseException:
                if proc.returncode is None:
                    proc.kill()
                await proc.wait()
                raise
            return proc

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = dict(cli="codex", argv=["cat"], arrivals=[[0, "s", "turn", "a", None, None, None]],
                        effects=[[[]]], boundaries=[[None]])
            with patch.object(asyncio, "create_subprocess_exec", delayed_handle):
                asyncio.run(replay(plan, root, root/"work", self.entry))
            self.assertEqual((root/"turn-0/stdout").read_bytes(), b"Q1_TURN s turn\n")
            spawn, reap = map(json.loads, (root/"client-lifecycle.jsonl").read_text().splitlines())
            step = json.loads((root/"wakes.jsonl").read_text())["step_ns"]
            self.assertLessEqual(spawn["requested_ns"], step)
            self.assertLessEqual(step, spawn["at_ns"])
            self.assertEqual(reap["returncode"], 0)

    def test_codex_long_identifier_is_streamed_without_truncation(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            turn = "t" * (select.PIPE_BUF * 32)
            plan = dict(cli="codex", argv=["cat"], arrivals=[[0, "s", turn, "a", None, None, None]],
                        effects=[[[]]], boundaries=[[None]])
            asyncio.run(replay(plan, root, root/"work", self.entry))
            self.assertEqual((root/"turn-0/stdout").read_text(), f"Q1_TURN s {turn}\n")

    def test_prompt_pipe_is_closed_when_launch_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = dict(cli="codex", argv=["cat"], arrivals=[[0, "s", "t", "a", None, None, None]],
                        effects=[[[]]], boundaries=[[None]])
            descriptors = Path("/proc/self/fd")
            before = set(descriptors.iterdir())
            with self.assertRaises(ExceptionGroup) as caught:
                asyncio.run(replay(plan, root, root/"work", root/"missing"))
            self.assertIsInstance(caught.exception.exceptions[0], FileNotFoundError)
            self.assertEqual(set(descriptors.iterdir()), before)

    def test_dependency_session_resume_and_client_reaping(self):
        stub = """
import json, os, sys
print(json.dumps([sys.stdin.readline().strip(), sys.argv[1:], os.getcwd(), os.getpid()]))
print("client stderr", file=sys.stderr)
"""
        arrivals = [[0, "copy", "first", "a", None, None, None],
                    [0, "copy", "next", "a", None, None, "first"],
                    [0, "copy", "peer", "b", None, None, "first"]]
        plan = dict(cli="codex", argv=[sys.executable, "-c", stub, "-"], arrivals=arrivals,
                    effects=[[[]]] * 3, boundaries=[[None]] * 3)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            summary = asyncio.run(replay(plan, root, root/"work", self.entry))
            self.assertEqual(summary["completed_turns"], 3)
            def rows(name):
                return [json.loads(line) for line in (root/name).read_text().splitlines()]
            wakes = {r["turn_id"]: r for r in rows("wakes.jsonl")}
            finishes = {r["turn_id"]: r for r in rows("finished.jsonl")}
            clients = rows("client-lifecycle.jsonl")
            self.assertEqual(len(clients), 6)
            for i, (_, _, turn, *_) in enumerate(arrivals):
                dest = root/f"turn-{i}"
                prompt, args, cwd, pid = json.loads((dest/"stdout").read_text())
                self.assertEqual((dest/"stderr").read_text(), "client stderr\n")
                self.assertEqual(prompt, f"Q1_TURN copy {turn}")
                self.assertEqual(args, ["resume", "--last", "-"] if i == 1 else ["-"])
                self.assertEqual(Path(cwd), root/"work"/str(int(i == 2))/"cwd")
                span = [r for r in clients if r["turn_id"] == turn]
                self.assertEqual([(r["event"], r["pid"]) for r in span], [("spawn", pid), ("reap", pid)])
                self.assertEqual(span[1]["returncode"], 0)
                self.assertLessEqual(span[1]["at_ns"], finishes[turn]["finished"])
                if i:
                    self.assertLessEqual(wakes["first"]["step_ns"], wakes[turn]["published_ns"])
            self.assertLessEqual(finishes["first"]["finished"], wakes["next"]["step_ns"])

    def test_failed_client_is_reaped_and_its_output_is_kept(self):
        plan = dict(cli="claude", argv=["sh", "-c", "echo partial; exit 19"],
                    arrivals=[[0, "s", "t", "owner", None, None, None]], effects=[[[]]], boundaries=[[None]])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with self.assertRaises(ExceptionGroup):
                asyncio.run(replay(plan, root, root/"work", self.entry))
            self.assertEqual((root/"turn-0/stdout").read_text(), "partial\n")
            spawned, reaped = map(json.loads, (root/"client-lifecycle.jsonl").read_text().splitlines())
            self.assertEqual((spawned["pid"], reaped["event"], reaped["returncode"]),
                             (reaped["pid"], "reap", 19))
            self.assertEqual((root/"finished.jsonl").read_text(), "")

    def test_cancellation_during_launch_records_and_reaps_without_delivering(self):
        create = asyncio.create_subprocess_exec
        plan = dict(cli="codex", argv=["sleep", "60"], arrivals=[[0, "s", "t", "a", None, None, None]],
                    effects=[[[]]], boundaries=[[None]])

        async def cancel_in_flight(root):
            started = asyncio.Event()
            release = asyncio.Event()
            child = None

            async def delayed_handle(*args, **kwargs):
                nonlocal child
                child = await create(*args, **kwargs)
                started.set()
                try:
                    await release.wait()
                except asyncio.CancelledError:
                    # Simulate asyncio closing a transport before returning the handle.
                    child.kill()
                    await child.wait()
                    raise
                return child

            with patch.object(asyncio, "create_subprocess_exec", delayed_handle):
                task = asyncio.create_task(replay(plan, root, root/"work", self.entry))
                try:
                    await asyncio.wait_for(started.wait(), 5)
                    task.cancel()
                    await asyncio.sleep(0)
                    release.set()
                    with self.assertRaises(asyncio.CancelledError):
                        await asyncio.wait_for(task, 5)
                    self.assertEqual(child.returncode, -9)
                    return child.pid
                finally:
                    release.set()
                    if child is not None and child.returncode is None:
                        child.kill()
                        await child.wait()

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pid = asyncio.run(cancel_in_flight(root))
            spawn, reap = map(json.loads, (root/"client-lifecycle.jsonl").read_text().splitlines())
            self.assertEqual((spawn["event"], spawn["pid"]), ("spawn", pid))
            self.assertEqual((reap["event"], reap["pid"], reap["returncode"]), ("reap", pid, -9))
            self.assertEqual((root/"wakes.jsonl").read_text(), "")
            self.assertEqual((root/"finished.jsonl").read_text(), "")

    @unittest.skipUnless(hasattr(os, "pidfd_open"), "requires Linux pidfds")
    def test_cancel_after_exit_preserves_pending_status(self):
        # Hold the event loop between kernel exit and asyncio's waitpid callback.
        # Cancellation here must keep the real status in the lifecycle receipt.
        launch = trace_cli_worker.launch_client
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            release = root/"release"
            script = """
import sys, time
from pathlib import Path
deadline = time.monotonic() + 5
while not Path(sys.argv[1]).exists() and time.monotonic() < deadline:
    time.sleep(0.005)
sys.exit(23)
"""
            plan = dict(cli="codex", argv=[sys.executable, "-c", script, str(release)],
                        arrivals=[[0, "s", "t", "a", None, None, None]],
                        effects=[[[]]], boundaries=[[None]])

            async def cancelled_launch(*args, **kwargs):
                requested, child, _ = await launch(*args, **kwargs)
                fd = os.pidfd_open(child.pid)
                try:
                    release.touch()
                    self.assertEqual(select.select([fd], [], [], 5)[0], [fd])
                    self.assertIsNone(child.returncode)
                finally:
                    os.close(fd)
                return requested, child, asyncio.CancelledError()

            with patch.object(trace_cli_worker, "launch_client", cancelled_launch):
                asyncio.run(replay(plan, root, root/"work", self.entry))
            spawn, reap = map(json.loads, (root/"client-lifecycle.jsonl").read_text().splitlines())
            self.assertEqual((reap["event"], reap["pid"], reap["returncode"]), ("reap", spawn["pid"], 23))
            self.assertEqual((root/"wakes.jsonl").read_text(), "")
            self.assertEqual((root/"finished.jsonl").read_text(), "")

    def test_failure_blocks_an_already_queued_launch(self):
        create = asyncio.create_subprocess_exec
        launched = []

        async def failing(*args, **kwargs):
            launched.append(args[1].parent.name)
            proc = await create(*args, **kwargs)
            await proc.wait()

            async def report_exit():
                # The entry wakes the dependent. Let it queue its launch just
                # before the first task reports the error to the task group.
                await asyncio.sleep(0)
                return proc.returncode

            proc.wait = report_exit
            return proc

        plan = dict(cli="claude", argv=["sh", "-c", "exit 19"],
                    arrivals=[[0, "s", "first", "a", None, None, None],
                              [0, "s", "second", "b", None, None, "first"]],
                    effects=[[[]]] * 2, boundaries=[[None]] * 2)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with patch.object(asyncio, "create_subprocess_exec", failing):
                with self.assertRaises(ExceptionGroup) as caught:
                    asyncio.run(replay(plan, root, root/"work", self.entry))
            self.assertIn("exited 19", str(caught.exception.exceptions[0]))
            self.assertEqual(launched, ["turn-0"])
            self.assertEqual(json.loads((root/"wakes.jsonl").read_text())["turn_id"], "first")
            self.assertEqual((root/"finished.jsonl").read_text(), "")

    def test_failure_reaps_a_concurrent_client(self):
        stub = """
import os, signal, sys, time
from pathlib import Path
ready = Path(sys.argv[1])
if sys.argv[2].endswith("waiting"):
    ready.write_text(str(os.getpid()))
    signal.pause()
deadline = time.monotonic() + 5
while not ready.exists() and time.monotonic() < deadline:
    time.sleep(0.01)
sys.exit(19)
"""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            plan = dict(cli="claude", argv=[sys.executable, "-c", stub, str(root/"ready")],
                        arrivals=[[0, "s", t, t, None, None, None] for t in ("waiting", "failed")],
                        effects=[[[]]] * 2, boundaries=[[None]] * 2)
            with self.assertRaises(ExceptionGroup):
                asyncio.run(replay(plan, root, root/"work", self.entry))
            journal = list(map(json.loads, (root/"client-lifecycle.jsonl").read_text().splitlines()))
            self.assertEqual(len(journal), 4)
            reaped = {r["turn_id"]: r for r in journal if r["event"] == "reap"}
            self.assertEqual(reaped["failed"]["returncode"], 19)
            self.assertEqual(reaped["waiting"]["returncode"], -9)
            self.assertEqual(reaped["waiting"]["pid"], int((root/"ready").read_text()))


if __name__ == "__main__":
    unittest.main()
