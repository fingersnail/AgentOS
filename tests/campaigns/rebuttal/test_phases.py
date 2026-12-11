"""Exercise the gpusrv62 phase boundary with private locks, real FDs and short child processes."""
from contextlib import ExitStack
import csv
import fcntl
import json
import multiprocessing
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from repro import ROOT
from benchmarks.artifacts import digest_file, read_json, save_json
from campaigns.rebuttal import phases, slots
from export import export


def write_checker_bundle(directory, source, *, outputs=(), reference=None):
    from q1.file_plan import canonical, digest
    from q1.recorded_plan import round_identity, script_digest
    from q1.terminalbench import COMMIT

    blobs = directory / "blobs"
    blobs.mkdir(parents=True)
    def store(data):
        checksum = digest(data)
        (blobs / checksum).write_bytes(data)
        return checksum

    rounds = []
    if outputs:
        ops = [dict(tool="declare_delivery", outputs=list(outputs))]
        rounds.append(dict(ordinal=0, status="complete", http_status=200,
                           operations=ops, **round_identity(canonical(ops))))
    rounds.append(dict(ordinal=len(rounds), status="complete", http_status=200,
                       operations=[dict(tool="complete")], **round_identity(b"complete")))
    script = dict(task="sum", commit=COMMIT, rounds=rounds, script_sha256=script_digest(rounds))
    pack = dict(task="sum", commit=COMMIT, schema=1, initial={}, oracle={},
                layout=dict(directories={}, files={}), provider_source=source,
                instruction=store(b"Add 1 and 2."), tool_volume_sha256=None)
    if reference is not None:
        pack["reference_argv0_sha256"] = script["source_sha256"] = store(reference)
    pack["script"] = store(canonical(script))
    pack["blobs"] = sorted(p.name for p in blobs.iterdir())
    raw = canonical(pack)
    (directory / "bundle.json").write_bytes(raw)
    return digest(raw)


class PhaseTests(unittest.TestCase):
    def setUp(self):
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.tmp = Path(self.stack.enter_context(TemporaryDirectory()))
        self.archive = self.tmp / "archive"
        self.cell = self.archive / "hello"
        self.work = self.tmp / "work"
        self.work.mkdir()
        (self.tmp / "vm").mkdir()
        self.stack.enter_context(patch.object(slots, "SLOT_DIR", self.tmp))
        self.stack.enter_context(patch.object(slots, "kit", return_value=self.tmp))
        self.stack.enter_context(patch.object(slots, "GRADE_LOCK", self.tmp / "grade.lock"))
        self.stack.enter_context(patch.object(slots, "available_mib", return_value=slots.MIN_AVAILABLE_MIB))
        self.grade_group = sorted(os.sched_getaffinity(0))[-2:]
        self.stack.enter_context(patch.object(slots.socket, "gethostname", return_value="gpusrv62"))
        real_grade_cpus = slots.grade_cpus
        def grade_cpus(topology=None):
            return set(self.grade_group) if topology is None else real_grade_cpus(topology)
        self.stack.enter_context(patch.object(slots, "grade_cpus", grade_cpus))
        self.ctx = multiprocessing.get_context("fork")
        self.plan = dict(sides=["on", "off"], task="hello", width=1, bundle_sha256="bundle",
                         kernel_sha256="kernel")
        save_json(self.archive / "registration.json", dict(tasks=["hello"], width=1, delay="none",
                  slot="0", timing_cpus=list(range(8)), elf_sha256="kernel", adapter_commit="adapter"))
        save_json(self.work / "result.json", dict(stage="awaiting-grade", passed=False))
        for side in self.plan["sides"]:
            data = self.work / side / "data"
            save_json(data / "gateway-outputs.json", {})
            (data / "delay.jsonl").write_text("")
            save_json(data / "logical-plans.json", {"hello": {"sha256": "script"}})
            save_json(data / "capture.json", dict(bundle_sha256="bundle", elf_sha256="kernel",
                script_sha256="script", model_io=int(side == "on"), rows=[dict(id=0, answer_sha256="answer")],
                outputs_sha256=digest_file(data / "gateway-outputs.json"), delay_sha256=digest_file(data / "delay.jsonl")))
            save_json(data.parent / "capture-stage.json", {"capture": {"rc": 0}})

    def seal(self, ok=True):
        phases.seal(self.cell, self.work, self.plan, ok)

    def start(self, target):
        proc = self.ctx.Process(target=target)
        proc.start()
        def finish():
            if proc.is_alive():
                proc.kill()
            proc.join(timeout=10)
        self.addCleanup(finish)
        return proc

    def coverage(self, name):
        out = self.tmp / name
        export(self.archive, out)
        with (out / "coverage.csv").open() as stream:
            return next(csv.DictReader(stream))

    def test_timing_slots_share_the_vm_and_exclude_conflicting_reservations(self):
        def reserve(slot):
            entered, contended, release = (self.ctx.Event() for _ in range(3))
            def run():
                from vm_lease import reservation
                flock = fcntl.flock
                def observe(handle, mode):
                    try:
                        return flock(handle, mode)
                    except BlockingIOError:
                        contended.set()
                        raise
                lease = reservation([self.tmp / "vm/vm.lock"]) if slot is None else slots.capture_lease(slot)
                with patch.object(fcntl, "flock", observe), lease as env:
                    if slot is not None:
                        # A child can reuse its parent's lease across exec with all child FDs closed.
                        check = ("import os, sys; from pathlib import Path; from campaigns.rebuttal import slots; "
                                 "slots.socket.gethostname=lambda: 'gpusrv62'; slots.SLOT_DIR=Path(sys.argv[1]); assert slots.owns_capture(sys.argv[2]); "
                                 "from vm_lease import inherited; assert inherited(slots.kit()/'vm/vm.lock'); "
                                 "del os.environ['AGENT_OS_VM_LEASE_MODE']; "
                                 "assert not inherited(slots.kit()/'vm/vm.lock')")
                        subprocess.run([ROOT / "tools/remote-vm-run.sh", sys.executable, "-B", "-c",
                                        check, self.tmp, slot], env=dict(os.environ, **env), timeout=8, check=True)
                    entered.set()
                    release.wait(20)
            proc = self.start(run)
            self.addCleanup(release.set)
            return proc, entered, contended, release

        for holder, contender in (("0", "0"), ("physical", "0"), ("physical", "1"),
                                  ("0", None), (None, "1")):
            with self.subTest(holder=holder, contender=contender):
                proc, entered, _, release = reserve(holder)
                self.assertTrue(entered.wait(10))
                waiter, admitted, blocked, finish = reserve(contender)
                self.assertTrue(blocked.wait(8))
                self.assertFalse(admitted.is_set())
                release.set()
                self.assertTrue(admitted.wait(10))
                finish.set()
                for child in (proc, waiter):
                    child.join(10)
                    self.assertEqual(child.exitcode, 0)
        first, entered, _, release = reserve("0")
        self.assertTrue(entered.wait(10))
        second, admitted, _, finish = reserve("1")
        self.assertTrue(admitted.wait(10))
        self.assertTrue(first.is_alive())
        for child, event in ((first, release), (second, finish)):
            event.set()
            child.join(10)
            self.assertEqual(child.exitcode, 0)

    def test_next_capture_and_grading_reservations(self):
        with slots.capture_lease("0"):
            self.seal()
        entered, release, second = (self.ctx.Event() for _ in range(3))
        def slow(work, plan):
            self.assertEqual(os.sched_getaffinity(0), slots.grade_cpus())
            (fd,) = slots.grade_fds(os.environ)
            check = ("import os,sys; from pathlib import Path; "
                     "assert 'FLOCK' in Path('/proc/self/fdinfo/'+sys.argv[1]).read_text(); "
                     "assert all(not str(p.resolve()).endswith(('vm.lock','slot-0.lock')) "
                     "for p in Path('/proc/self/fd').iterdir())")
            subprocess.run([sys.executable, "-c", check, str(fd)], check=True, pass_fds=(fd,))
            with slots.grade_lease():
                entered.set()
                if not release.wait(15):
                    raise RuntimeError("next capture could not enter")
            save_json(work / "result.json", dict(passed=True))
            return True
        def slow_worker():
            if not phases.score(self.cell, slow):
                raise RuntimeError("slow check failed")
        worker = self.start(slow_worker)
        self.assertTrue(entered.wait(10))
        def next_capture():
            with slots.capture_lease("0") as env:
                self.assertEqual(set(env["AGENT_OS_QEMU_CHECK_CPUS"].split(",")), set(map(str, range(8))))
                self.assertEqual(len(slots.capture_fds(env)), 2)
                second.set()
        successor = self.start(next_capture)
        self.assertTrue(second.wait(5))
        successor.join(5)
        self.assertEqual(successor.exitcode, 0)
        with slots.GRADE_LOCK.open("a") as fd, self.assertRaises(BlockingIOError):
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.assertEqual(self.coverage("running")["status"], "grading-running")
        release.set()
        worker.join(10)
        self.assertEqual(worker.exitcode, 0)
        self.assertTrue(phases.score(self.cell, lambda *_: self.fail("repeated successful grade")))
        self.assertEqual(phases.state(self.cell)["attempt"], 1)

    def test_interrupted_failed_and_retried_without_recapture(self):
        self.seal()
        raw = phases.inventory(self.cell / "raw")
        self.assertEqual(self.coverage("pending")["grading_status"], "pending")
        def die(work, plan):
            os._exit(19)
        lost = self.start(lambda: phases.score(self.cell, die))
        lost.join(10)
        self.assertEqual(lost.exitcode, 19)
        self.assertEqual(self.coverage("interrupted")["grading_status"], "interrupted")
        def fail(work, plan):
            save_json(work / "result.json", dict(passed=True, answers_matched=True, off_over_on=9))
            return False
        self.assertFalse(phases.score(self.cell, fail))
        self.assertEqual(self.coverage("failed")["grading_status"], "failed")
        with (self.tmp / "failed/pairs.csv").open() as stream:
            self.assertEqual(next(csv.DictReader(stream))["off_over_on"], "")
        self.assertEqual(read_json(self.cell / "score-attempts/1/state.json")["grading"], "interrupted")
        def succeed(work, plan):
            save_json(work / "result.json", dict(passed=True))
            return True
        self.assertTrue(phases.score(self.cell, succeed))
        self.assertEqual(phases.state(self.cell)["attempt"], 3)
        self.assertEqual(phases.inventory(self.cell / "raw"), raw)
        self.assertEqual(self.coverage("retry")["status"], "passed")
        (self.cell / "raw/on/data/delay.jsonl").write_text("changed")
        with self.assertRaisesRegex(ValueError, "seal"):
            self.coverage("tampered")

    def test_outer_locks_memory_and_failed_capture(self):
        timing_lock = self.tmp / "agent-os-rebuttal-slot-0.lock"
        with timing_lock.open("a") as lease:
            fcntl.flock(lease, fcntl.LOCK_EX)
            with self.assertRaisesRegex(RuntimeError, "slot-0.lock"):
                slots.require_independent()
            code = ("from campaigns.rebuttal.slots import timing_owners; import os,sys; "
                    "owners=timing_owners(); assert any(p==os.getpid() and f==int(sys.argv[1]) "
                    "for p,f,name in owners)")
            subprocess.run([sys.executable, "-c", code, str(lease.fileno())], pass_fds=(lease.fileno(),),
                           env=dict(os.environ, PYTHONPATH=str(ROOT / "tests")), check=True)
        self.seal()
        with patch.object(slots, "available_mib", return_value=100):
            self.assertFalse(phases.score(self.cell, lambda *_: self.fail("admitted above memory limit")))
        self.assertIn("MiB", phases.state(self.cell)["reason"])
        other = self.archive / "incomplete"
        phases.seal(other, self.work, self.plan, False)
        self.assertFalse(phases.score(other, lambda *_: self.fail("graded a failed capture")))
        self.assertEqual(phases.state(other)["grading"], "not-run")

    def test_capture_state_and_admission_survive_controller_loss(self):
        begun = self.ctx.Event()
        leave = self.ctx.Event()
        def collect():
            with phases.collection(self.cell, "0"):
                begun.set()
                leave.wait(10)
        process = self.start(collect)
        self.assertTrue(begun.wait(5))
        self.assertEqual(self.coverage("busy")["status"], "capture-running")
        process.kill()
        process.join(5)
        self.assertEqual(self.coverage("lost")["status"], "capture-interrupted")
        with phases.collection(self.cell, "0"):
            self.seal()
        self.assertEqual(self.coverage("sealed")["status"], "grading-pending")

    def test_registered_campaign_resumes_only_grading_and_exports_capture_clocks(self):
        self.check_replay_pair(noise=False, passed=True)

    def test_disturbed_pair_finishes_original_grading_without_a_ratio(self):
        self.check_replay_pair(noise=True, passed=True)

    def test_disturbed_pair_keeps_original_grade_failure(self):
        self.check_replay_pair(noise=True, passed=False)

    def check_replay_pair(self, *, noise, passed):
        import campaign
        import score
        kernel = self.tmp / "kernel"
        kernel.write_bytes(b"stock")
        sha = digest_file(kernel)
        identity = dict(kernel_commit="kernel", stock_elf_sha256=sha, probe_elf_sha256="probe",
                        adapter_commit="adapter", checker_image_sha256=None)
        exp, key = "E6", "model-io-hello"
        arms = [[side, ["model_pair.py", "--", "gateway", "--width", "1", "--sha256", "bundle"]]
                for side in ("on", "off")]
        assets = dict(kernel=str(kernel), probe_kernel=str(kernel), cache=str(self.tmp),
                      checker_image=None, toolbox=None, budget_ledger=None)
        reg = self.archive / "registration.json"
        timing_group = sorted(os.sched_getaffinity(0))
        save_json(reg, dict(phase_protocol=1, smoke=True, jobs=[[exp, key, arms]], elf_sha256=sha,
                            adapter_commit="adapter", **({"cpus": timing_group} if noise else {})))
        plan = dict(kind="campaign", experiment=exp, key=key, arms=arms, sides=["on", "off"],
                    identity=identity, assets=assets, slot="0", timeout=30, idle_timeout=10,
                    registration_sha256=digest_file(reg))
        cell, group = self.archive / exp / key, self.tmp / "group"
        group.mkdir()
        options = SimpleNamespace(kernel=kernel, probe_kernel=kernel, slot="0", timeout=30,
                                  idle_timeout=10, toolbox=None, checker_image=None)
        commands = []
        def child(argv, folder, stage, env, cwd, idle, limit):
            phase = argv[argv.index("--phase") + 1]
            commands.append((folder.name, phase))
            data = folder / "data"
            if phase == "capture":
                save_json(data / "capture.json", dict(status="collected", elf_sha256=sha, script_sha256="script",
                          bundle_sha256="bundle", model_io=int(folder.name == "on"),
                          rows=[dict(id=0, answer_sha256="answer", start_ns=1, end_ns=11)]))
                save_json(folder / "placement.json", dict(assigned=timing_group))
                causes = [dict(criterion="timing-core-busy")] if noise and folder.name == "on" else []
                save_json(folder / "load.json", dict(causes=causes, external_busy_fraction=0.51 if causes else 0.01))
            else:
                raw = read_json(data / "capture.json")
                raw["rows"][0]["passed"] = passed or folder.name == "off"
                save_json(data / "trial.json", dict(raw, status="complete"))
            return 0
        with (patch.object(campaign, "timing_cpus", return_value=timing_group),
              patch.object(campaign, "monitored", child), patch.object(score, "checkout"), patch.dict(os.environ)):
            with phases.collection(cell, "0") as env:
                ok = campaign.execute_cell(options, group, plan, self.tmp, self.tmp, "capture", env)
                phases.seal(cell, group, plan, ok)
            self.assertEqual(self.coverage("campaign-pending")["status"], "grading-pending")
            self.assertEqual(score.run_cell(cell), passed)
        self.assertEqual(commands, [("on", "capture"), ("off", "capture"), ("on", "grade"), ("off", "grade")])
        result = self.coverage("campaign-graded")
        self.assertEqual(result["grading_status"], "complete" if passed else "failed")
        self.assertEqual(result["off_over_on"], "" if noise else "1.0")
        if noise and passed:
            self.assertEqual(result["status"], "timing-ineligible")
            self.assertEqual(json.loads(result["timing_issues"]), {"on": "D71 disturbance timing-core-busy"})
        if not passed:
            self.assertEqual(result["status"], "grading-failed")
        for side, _ in arms:
            self.assertEqual(read_json(cell / side / "receipt.json")["elapsed_ns"],
                             read_json(cell / "raw" / side / "receipt.json")["elapsed_ns"])

    def test_e6_checkers_share_one_cell_deadline(self):
        import campaign

        kernel = self.tmp / "kernel"
        kernel.write_bytes(b"stock")
        identity = dict(kernel_commit="kernel", stock_elf_sha256=digest_file(kernel),
                        probe_elf_sha256="probe", adapter_commit="adapter", checker_image_sha256="image")
        options = SimpleNamespace(kernel=kernel, probe_kernel=kernel, checker_image=self.tmp / "image",
                                  slot="0", timeout=10, idle_timeout=1, toolbox=None)
        command = ["model_pair.py", "--", "replay", "--timeout", "2"]
        plan = dict(experiment="E6", key="native-example-1", arms=[(s, command) for s in ("A", "B")],
                    identity=identity)
        for duration, limits in ((4, [10, 6]), (11, [10])):
            with self.subTest(first_duration=duration):
                group = self.tmp / str(duration)
                for side, _ in plan["arms"]:
                    save_json(group / side / "data/capture.json", {})
                    save_json(group / side / "receipt.json", dict(status="captured", elapsed_ns=1, command=command, exit_code=0))
                now = [100]
                observed = []

                def child(argv, folder, stage, env, cwd, idle, limit):
                    wrapper, replay = argv[:argv.index("--")], argv[argv.index("--") + 1:]
                    self.assertEqual(wrapper[wrapper.index("--checker-timeout") + 1], "10")
                    self.assertEqual(replay[replay.index("--timeout") + 1], "2")
                    self.assertEqual(idle, limit)
                    observed.append(limit)
                    now[0] += duration
                    return 7 if folder.name == "B" else 0

                with patch.object(campaign.time, "monotonic", side_effect=lambda: now[0]), patch.object(campaign, "monitored", child):
                    self.assertFalse(campaign.execute_cell(options, group, plan, self.tmp, self.tmp, "grade", {}))
                self.assertEqual(observed, limits)
                self.assertEqual(read_json(group / "B/receipt.json")["exit_code"], 7 if duration == 4 else 124)

    def test_native_guest_grades_a_single_delivered_file(self):
        import base64
        from contextlib import nullcontext
        from hashlib import sha256

        import checker_vm
        from q1 import bundle_task
        from q1.tasks import Task

        task = Task(name="sum", family="data", instruction="Add 1 and 2.", files={}, output="answer.json",
                    expected={"sum": 3})
        for answer, code in ((b'{"sum":3}', 0), (b'{"sum":4}', 1)):
            with self.subTest(answer=answer):
                root = self.tmp / str(code)
                data = root / "out/data"
                data.mkdir(parents=True)
                (data / "delay.jsonl").touch()
                spec = dict(elf_sha256="elf", bundle_sha256="bundle", width=1)
                save_json(root / "m7/input.json", spec)
                digest = sha256(answer).hexdigest()
                delivered = dict(path="app/answer.json", sha256=digest, bytes=len(answer),
                                 base64=base64.b64encode(answer).decode())
                save_json(data / "gateway-outputs.json", [dict(id=0, file=delivered)])
                save_json(data / "logical-plans.json", {task.name: dict(rounds=[], sha256="script")})
                row = dict(id=0, task=task.name, answer_sha256=digest, file=delivered,
                           start_ns=1, end_ns=2, message="one")
                save_json(data / "capture.json", dict(**spec, delay_sha256=digest_file(data / "delay.jsonl"),
                          outputs_sha256=digest_file(data / "gateway-outputs.json"), script_sha256="script",
                          bundle_adapter_sha256={}, rows=[row], actual_http=0, expected_http=0))
                mounts = {p: root / p.lstrip("/") for p in
                          ("/out/data", "/m7/input.json", "/m7/bundle", "/m7/volume.img", "/tmp/offline/cache")}
                with (patch.object(checker_vm, "Path", side_effect=lambda p: mounts.get(str(p), Path(p))),
                      patch.object(bundle_task, "checked_task", return_value=nullcontext((task, {})))):
                    self.assertEqual(checker_vm.guest(), code)
                result = read_json(data / "trial.json")
                record = read_json(data / result["rows"][0]["check_record"])
                self.assertEqual(record["first"]["passed"], code == 0)

    def test_checker_launch_inherits_only_grade_lease_and_original_exit(self):
        from checker_vm import run
        from q1 import reference_plan
        from textwrap import dedent
        adapter = self.tmp / "src"
        source = adapter / "tests/campaigns/rebuttal/checker_vm.py"
        source.parent.mkdir(parents=True)
        source.write_text("# frozen guest checker")
        (adapter / "tests/q1").mkdir()
        (adapter / "tests/q1/bundle_task.py").touch()
        index = self.tmp / "private" / "fixtures/terminal-bench-solutions.json"
        save_json(index, dict(deliveries={"sum": ["/app/answer"], "other": ["/app/other"]},
                              solutions={"other": ["private-path", "private-blob"]}))
        tracked = adapter / "tests/fixtures" / index.name
        save_json(tracked, read_json(index))
        subprocess.run(["git", "init", "-q", str(adapter)], check=True)
        subprocess.run(["git", "add", "tests"], cwd=adapter, check=True)
        image = self.tmp / "image"
        (image / "grade-job").mkdir(parents=True)
        for name in ("check.sh", "system.tar"):
            (image / "grade-job" / name).write_bytes(b"original")
        bundle = self.tmp / "bundle"
        bundle_sha = write_checker_bundle(bundle, "recorded")
        (self.tmp / "cache/verifier").mkdir(parents=True)
        exe = self.tmp / "vm/bin/qemu-system-x86_64"
        exe.parent.mkdir()
        exe.write_text("#!/usr/bin/env python3\n" + dedent("""
            import json, os, sys, tarfile
            from pathlib import Path
            assert "AGENT_OS_VM_RESERVED" not in os.environ
            assert sorted(os.sched_getaffinity(0)) == list(map(int, os.environ["EXPECTED_GRADE_CPUS"].split(",")))
            fd = sys.argv[sys.argv.index("-add-fd")+1].split(",")[0].split("=")[1]
            held = [p.name for p in Path("/proc/self/fdinfo").iterdir()
                    if p.exists() and "FLOCK" in p.read_text()]
            assert held == [fd]
            job = next(arg for arg in sys.argv if "mount_tag=job," in arg)
            with tarfile.open(Path(job.split("path=")[1].split(",")[0])/"adapter.tar") as archive:
                name = "src/tests/fixtures/terminal-bench-solutions.json"
                assert archive.getnames().count(name) == 1
                entry = json.load(archive.extractfile(name))
                assert entry["deliveries"] == {"sum": ["/app/answer"]} and entry["solutions"] == {}
            output = next(arg for arg in sys.argv if "mount_tag=results," in arg)
            arm = Path(output.split("path=")[1].split(",")[0])
            (arm / "guest-exit").write_text("7")
        """))
        exe.chmod(0o755)
        args = SimpleNamespace(arm=self.work, image=image, cache=self.tmp / "cache",
                               bundle=bundle, volume=None, kernel_sha="k",
                               bundle_sha=bundle_sha, width=1, timeout=5)
        with (patch.dict(os.environ, TMPDIR=str(self.tmp), EXPECTED_GRADE_CPUS=",".join(map(str, self.grade_group))),
              patch("checker_vm.__file__", str(source)), patch.object(reference_plan, "INDEX", index)):
            self.assertEqual(run(args), 7)
        evidence = read_json(self.work / "grading-resource.json")
        self.assertEqual(evidence["qemu_cpus"], self.grade_group)
        self.assertLessEqual(evidence["qemu_started_ns"], evidence["qemu_ended_ns"])

    def test_checker_index_uses_explicit_paths_and_validates_reference_identity(self):
        from hashlib import sha1
        from checker_vm import checker_index
        from q1 import reference_plan, replay_bundle
        index = self.tmp / "external" / "fixtures/terminal-bench-solutions.json"
        bundle = self.tmp / "recorded"
        sha = write_checker_bundle(bundle, "recorded", outputs=["/app/report"])
        with patch.object(reference_plan, "INDEX", index):
            self.assertEqual(checker_index(bundle, sha)["deliveries"], {"sum": ["/app/report"]})
            with self.assertRaisesRegex(ValueError, "manifest SHA-256"):
                checker_index(bundle, "0" * 64)
        bundle = self.tmp / "reference"
        source = b"echo 3 > /app/report\n"
        sha = write_checker_bundle(bundle, "reference_solution", outputs=["/app/report"], reference=source)
        upstream = ["sum/solution.sh", sha1(f"blob {len(source)}\0".encode() + source).hexdigest()]
        save_json(index, dict(solutions={"sum": upstream, "other": ["other/solution.sh", "unused"]}))
        with patch.object(reference_plan, "INDEX", index), patch.object(replay_bundle, "INDEX", index):
            metadata = checker_index(bundle, sha)
            self.assertEqual(metadata["solutions"], {"sum": upstream})
            self.assertEqual(metadata["deliveries"], {})
            save_json(index, dict(solutions={"sum": ["sum/solution.sh", "0" * 40]}))
            with self.assertRaisesRegex(ValueError, "upstream script"):
                checker_index(bundle, sha)

    def test_topology_must_isolate_siblings(self):
        for cpu in range(18):
            path = self.tmp / f"cpu{cpu}/topology/thread_siblings_list"
            path.parent.mkdir(parents=True)
            path.write_text(f"{cpu & ~1}-{cpu | 1}" if cpu < 16 else str(cpu))
        self.assertEqual(slots.grade_cpus(self.tmp), {16, 17})
        (self.tmp / "cpu1/topology/thread_siblings_list").write_text("1,16")
        with self.assertRaisesRegex(ValueError, "complete cores"):
            slots.grade_cpus(self.tmp)
