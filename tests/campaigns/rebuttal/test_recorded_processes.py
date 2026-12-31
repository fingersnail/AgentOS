"""Process visibility and lifetime at the fixed Linux terminal entry point."""
import asyncio
from concurrent.futures import ThreadPoolExecutor
import fcntl
import hashlib
import json
import os
from pathlib import Path
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from q1 import recorded_session
from q1.recorded_tools import RecordedTools


class RecordedSupervisorTest(unittest.TestCase):
    def run_job(self, job, source, limit_ms):
        deadline = time.monotonic_ns() + limit_ms * 1_000_000
        pid = recorded_session.start_supervisor(job, [sys.executable, "-c", source, str(job)],
                                                dict(deadline_ns=deadline))
        self.assertEqual(os.waitpid(pid, 0), (pid, 0))
        self.assertTrue(recorded_session.supervisor_ended(job))
        return json.loads((job / "exit").read_bytes())

    def test_waitable_exit_wins_over_group_signal(self):
        with tempfile.TemporaryDirectory() as directory:
            job = Path(directory)
            send = recorded_session.send_group

            def finish_before_signal(child, sig):
                # Run the child to completion in the gap between checking and
                # signalling. The kernel still accepts killpg for a zombie.
                (job / "finish").touch()
                os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOWAIT)
                return send(child, sig)

            source = """import os, sys, time
for _ in range(200):
    if os.path.exists(sys.argv[1] + '/finish'):
        print('done')
        break
    time.sleep(.01)
else:
    sys.exit(1)
"""
            with patch.object(recorded_session, "send_group", finish_before_signal):
                result = self.run_job(job, source, 50)
            self.assertEqual((result["state"], result["returncode"], result["total_bytes"]), ("exited", 0, 5))

    def test_deadline_still_stops_a_live_job(self):
        with tempfile.TemporaryDirectory() as directory:
            result = self.run_job(Path(directory), "import time; time.sleep(5)", 100)
            self.assertEqual((result["state"], result["returncode"]), ("timed_out", -9))

    def test_failed_leader_releases_its_helpers_lock(self):
        source = """import fcntl, os, signal, sys, time
with open(sys.argv[1] + '/lock', 'wb') as f:
    fcntl.flock(f, fcntl.LOCK_EX)
    if os.fork() == 0:
        time.sleep(5)
        os._exit(0)
    os.kill(os.getpid(), signal.SIGKILL)
"""
        with tempfile.TemporaryDirectory() as directory:
            job = Path(directory)
            result = self.run_job(job, source, 3000)
            self.assertEqual((result["state"], result["returncode"]), ("exited", -9))
            with (job / "lock").open("rb") as f:
                until = time.monotonic() + .5
                while True:
                    try:
                        fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
                        break
                    except BlockingIOError:
                        if time.monotonic() >= until:
                            self.fail("failed process left a helper holding its lock")
                        time.sleep(.01)


class RecordedLauncherLifetime(unittest.IsolatedAsyncioTestCase):
    async def test_native_cancel_and_child_deadline_disconnect_the_launcher(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from interpreters import Interpreter
            import terminal_bundles

        for cancel in (True, False):
            with self.subTest(native_cancel=cancel), tempfile.TemporaryDirectory() as directory, \
                    socket.socket(socket.AF_UNIX) as listener:
                endpoint = str(Path(directory) / "lane.sock")
                listener.bind(endpoint)
                listener.listen(1)
                listener.setblocking(False)
                # Point the real socket client at this peer and hold its registered request open.
                entry = (f"import sys; sys.path.insert(0, {str(ext)!r}); import recorded_lane; "
                         f"recorded_lane.SOCKET={endpoint!r}; sys.exit(recorded_lane.run_shell(sys.argv[1:]))")
                op = dict(tool="exec_command", arguments=dict(cmd="true"), terminal_observation=True)
                with patch.object(terminal_bundles, "RECORDED_EXEC", (sys.executable, "-c", entry)):
                    plan = terminal_bundles.linux_plan(dict(file_plan=dict(rounds=[[op]], final_tool_reply=True)),
                                                       terminal_job_lifetime_ms=8000 if cancel else 1500)
                code = plan["linux"][0].replace("cwd='/app'", f"cwd={directory!r}")
                worker = Interpreter("python", directory)
                request = asyncio.create_task(worker.execute(code))
                loop = asyncio.get_running_loop()
                launcher_pid = None
                try:
                    peer, _ = await asyncio.wait_for(loop.sock_accept(listener), 5)
                    with peer:
                        peer.setblocking(False)
                        launcher_pid, _, _ = struct.unpack("3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
                        self.assertEqual(await asyncio.wait_for(loop.sock_recv(peer, 1), 5), b"F")
                        if cancel:
                            request.cancel()
                            with self.assertRaises(asyncio.CancelledError):
                                await request
                        else:
                            result = await asyncio.wait_for(request, 5)
                            self.assertIn("TimeoutExpired", result["output"])
                        self.assertTrue(select.select([peer], [], [], 0)[0], "recorded launcher still connected")
                        self.assertEqual(peer.recv(1), b"")
                finally:
                    request.cancel()
                    await asyncio.gather(request, return_exceptions=True)
                    await worker.close()
                    if launcher_pid is not None:
                        try:
                            await asyncio.to_thread(os.waitpid, launcher_pid, 0)
                        except ChildProcessError:
                            pass


class RecordedObserverTest(unittest.TestCase):
    def test_import_in_recorded_shell_preserves_workspace(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from terminal_bundles import linux_plan

        cmd = """python3 -c 'from sample import answer; print(answer)' > result"""
        op = dict(tool="exec_command", arguments=dict(cmd=cmd))
        plan = linux_plan(dict(file_plan=dict(rounds=[[op]], final_tool_reply=True)))
        run = subprocess.run
        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ):
            os.environ.pop("PYTHONDONTWRITEBYTECODE", None)
            work = Path(directory)
            (work / "sample.py").write_text("answer = 42\n")

            def run_in_workspace(command, *, cwd, **kwargs):
                self.assertEqual(cwd, "/app")
                return run(command, cwd=work, **kwargs)

            with patch.object(subprocess, "run", side_effect=run_in_workspace):
                exec(plan["linux"][0], {})
            self.assertEqual((work / "result").read_text(), "42\n")
            self.assertEqual({p.name for p in work.iterdir()}, {"sample.py", "result"})

    def test_volume_observer_supplies_paths_only_to_the_recorded_child(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from terminal_bundles import linux_plan, run_session_observer

        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            journal = work / "observations"
            script_sha = hashlib.sha256(os.fsencode(directory)).hexdigest()
            script = dict(script_sha256=script_sha, rounds=[dict(operations=[dict(tool="message")])] * 2)
            stat = work.stat()
            job = Path("/tmp") / f"e1-session-{os.getuid()}-{stat.st_dev}-{stat.st_ino}-{script_sha}-41"
            self.addCleanup(shutil.rmtree, job, True)
            tools = RecordedTools(script, directory, job_lifetime_ms=8000, session_launcher=("/usr/bin/env",))
            command = ('while ! test -f release; do sleep 0.01; done\n'
                       'printf "%s\\n" "$PYTHONPATH" "$PATH" "$PYTHONDONTWRITEBYTECODE" > paths')
            events = [tools.session("open", 41, 0, 0, 50, command), tools.session("poll", 41, 1, 0, 50, "0")]
            plan = linux_plan(dict(file_plan=dict(rounds=[[op] for op in events], final_tool_reply=True),
                                   tool_volume_sha256=script_sha))
            self.assertEqual(plan["adapter_wait_ms"], {"0": 5050, "1": 5050})
            with patch.dict(os.environ, Q593_OBSERVATIONS=str(journal), LD_LIBRARY_PATH="/prior"):
                before = dict(os.environ)
                exec(plan["linux"][0], {})
                (work / "release").touch()
                exec(plan["linux"][1], {})
                root = "/opt/tbvolumes/" + script_sha
                self.assertEqual((work/"paths").read_text().splitlines(),
                                 [root + "/usr/lib/python3.12", root + "/opt/d70/bin:" + before["PATH"], "1"])
                self.assertEqual(json.loads((journal/"41-1-0.json").read_bytes())["exit_code"], 0)
                shared = work / "lib/x86_64-linux-gnu"
                shared.mkdir(parents=True)
                (shared / "libgfortran.so.5").touch()
                run_session_observer("import os, pathlib\ndef main(out):\n"
                                     "    pathlib.Path(out).write_text(os.environ['LD_LIBRARY_PATH'])",
                                     [str(work/"libs")], directory)
                self.assertEqual((work/"libs").read_text(), f"{shared}:/prior")
                self.assertEqual(before, dict(os.environ))

    def test_observer_keeps_worker_descriptors_private_and_reports_the_real_exit(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from terminal_bundles import linux_plan

        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            journal = work / "observations"
            script_sha = hashlib.sha256(os.fsencode(directory)).hexdigest()
            script = dict(script_sha256=script_sha, rounds=[dict(operations=[dict(tool="message")])] * 3)
            stat = work.stat()
            job = Path("/tmp") / f"e1-session-{os.getuid()}-{stat.st_dev}-{stat.st_ino}-{script_sha}-777"
            self.addCleanup(shutil.rmtree, job, True)
            tools = RecordedTools(script, directory, job_lifetime_ms=8000, session_launcher=("/usr/bin/env",))
            events = [
                tools.session("open", 777, 0, 0, 50, "exec /bin/sleep 30"),
                tools.session("interrupt", 777, 1, 0, 50, "130"),
                tools.session("poll", 777, 2, 0, 50, "0"),
            ]
            plan = linux_plan(dict(file_plan=dict(rounds=[[op] for op in events], final_tool_reply=True)))
            self.assertEqual(plan["adapter_wait_ms"], {"0": 5050, "1": 5050, "2": 5050})
            self.assertEqual(set(plan["job_lifetime_ms"].values()), {8000})
            context = {}
            original_cwd = os.getcwd()
            reader, writer = os.pipe()
            with os.fdopen(reader, "rb") as probe, patch.dict(os.environ, Q593_OBSERVATIONS=str(journal)):
                with os.fdopen(writer, "wb"):
                    exec(plan["linux"][0], context)
                self.assertTrue(select.select([probe], [], [], .5)[0], "job inherited the worker's descriptor")
                self.assertEqual(probe.read(1), b"")
                with ThreadPoolExecutor(max_workers=1) as pool:
                    pool.submit(os.getpid).result()
                    with patch.object(os, "fork", side_effect=AssertionError("forked a threaded interpreter")):
                        exec(plan["linux"][1], context)
                with self.assertRaisesRegex(RuntimeError, "poll exited 1"):
                    exec(plan["linux"][2], context)
            receipts = [json.loads((journal / f"777-{i}-0.json").read_bytes()) for i in range(3)]
            self.assertEqual([r["state"] for r in receipts], ["running", "exited", "exited"])
            self.assertTrue(receipts[1]["interrupted"])
            self.assertEqual([r["exit_code"] for r in receipts], [None, 130, 130])
            self.assertEqual(os.getcwd(), original_cwd)


@unittest.skipUnless(shutil.which("bwrap"), "requires Linux bubblewrap")
class RecordedProcessTest(unittest.TestCase):
    def test_live_session_survives_an_independent_process_query(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from terminal_bundles import RECORDED_EXEC, linux_plan

        query = "ps -ef | grep -E 'sigint_test|python3' | grep -v grep"
        start = ("readlink /proc/self/ns/pid > /app/session-ns\n"
                 "id -u > /tmp/session-uid\n"
                 "if [ \"$EXPECTED_UID\" = 0 ]; then echo registered > /usr/local/shared; fi\n"
                 "exec python3 -c 'import time; time.sleep(30)'")
        own_process = ("test -s /app/session-ns && test \"$(readlink /proc/self/ns/pid)\" != "
                       "\"$(cat /app/session-ns)\" || exit 3\n"
                       "cat /dev/null && test \"$(cat /tmp/session-uid)\" = \"$EXPECTED_UID\" && "
                       "test \"$(id -u)\" = \"$EXPECTED_UID\" || exit 4\n"
                       "if (echo data > /fixture/probe) 2>/dev/null; then exit 6; fi\n"
                       "if [ \"$EXPECTED_UID\" = 0 ]; then test \"$(cat /usr/local/shared)\" = registered || exit 5; fi\n"
                       "python3 -c 'import time; time.sleep(30)' & child=$!\n"
                       + query + "\nrc=$?\nkill \"$child\"\nwait \"$child\"\nexit \"$rc\"")
        running = "Process running with session ID 42\nOutput:\n"
        exited = "Process exited with code {}\nOutput:\n"
        sequence = [
            ("exec_command", dict(cmd=start, yield_time_ms=150), running),
            ("exec_command", dict(cmd=query), exited.format(1)),
            ("exec_command", dict(cmd=own_process), exited.format(0)),
            ("write_stdin", dict(session_id=42, yield_time_ms=50), running),
            ("write_stdin", dict(session_id=42, yield_time_ms=500, chars="\x03"), exited.format(130)),
        ]
        rounds = []
        for i, (name, args, output) in enumerate(sequence):
            op = dict(tool=name, arguments=args, call_id=str(i))
            rounds.append(dict(operations=[op], tool_results=[dict(call_id=str(i), output=output)]))
        tools = RecordedTools(dict(rounds=rounds, script_sha256="a" * 64), "/app", job_lifetime_ms=8000,
                              session_launcher=RECORDED_EXEC)
        operations = [[tools.translate(i, 0, turn["operations"][0])] for i, turn in enumerate(rounds)]
        plan = linux_plan(dict(file_plan=dict(rounds=operations, final_tool_reply=True)), terminal_job_lifetime_ms=8000)

        for mapped in (False, True):
            with self.subTest(mapped=mapped), tempfile.TemporaryDirectory() as work:
                locked = Path(work) / "fixture"
                locked.mkdir()
                command = ["bwrap", "--unshare-all", "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                           "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64", "--proc", "/proc",
                           "--dev", "/dev", "--tmpfs", "/tmp", "--dir", "/measure", "--ro-bind", str(ext), "/ext",
                           "--bind", work, "/app", "--ro-bind", str(locked), "/fixture",
                           "--setenv", "EXPECTED_UID", str(0 if mapped else os.getuid())]
                if mapped:
                    system = Path(work) / "local"
                    system.mkdir()
                    command += ["--ro-bind", "/usr", "/run/m7-task-usr", "--bind", str(system),
                                "/run/m7-task-usr/local", "/usr/bin/python3", "-IB", "/ext/recorded_lane.py", "lane"]
                command += ["/usr/bin/python3", "-B", "-c", "import json,sys\nfor step in json.load(sys.stdin): exec(step)"]
                result = subprocess.run(command, input=json.dumps(plan["linux"]), text=True,
                                        capture_output=True, timeout=15)
                self.assertEqual(result.returncode, 0, result.stderr + result.stdout[-1800:])
                self.assertIn("Q593 exit=1", result.stdout)
                receipts = [json.loads(line[5:]) for line in result.stdout.splitlines() if line.startswith("Q593 {")]
                self.assertEqual([r["state"] for r in receipts], ["running", "running", "exited"])
                self.assertTrue(receipts[-1]["interrupted"])
                self.assertEqual(receipts[-1]["exit_code"], 130)
