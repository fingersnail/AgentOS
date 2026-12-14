"""Exercise capture, deferred grading and the optional observer with a two-request tape."""
import base64
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from campaigns.rebuttal.checker_fixture import write_checker_bundle
from q1 import bundle_gateway as gateway, fixed_gateway, workspace_archive
from q1.bundle_task import BundleTask, participant
from q1.grading import delivery_failure
from q1.row_archive import checkpoint_pack, read_rows


def lines(path, rows):
    path.write_text("".join(json.dumps(row) + "\n" for row in rows))


class GatewayDiagnostics(unittest.TestCase):
    def test_killed_gateway_keeps_previous_deliveries_and_latest_clocks(self):
        path = self.root / "gateway-outputs.json"
        module = Path(gateway.__file__).with_name("row-archive.mjs").as_uri()
        writer = """
            const {RowArchive} = await import(process.argv[1]);
            const [directory, pack, path] = process.argv.slice(2);
            const archive = new RowArchive(directory, pack);
            const rows = [{id: 0, file: {path: 'app/猫', base64: 'AQI='}}, {id: 1, reply: null}];
            await archive.checkpoint(path, rows);
            rows[0].end_ns = 17;
            rows[1].reply = 'complete';
            await archive.checkpoint(path, rows);
            await archive.store({base64: 'Aw=='});
            process.kill(process.pid, 'SIGKILL');
        """
        expected = [{"id": 0, "file": {"path": "app/猫", "base64": "AQI="}, "end_ns": 17},
                    {"id": 1, "reply": "complete"}]
        with checkpoint_pack(path) as pack:
            result = subprocess.run(["node", "--input-type=module", "-e", writer, module, self.root, pack, path])
            self.assertEqual(result.returncode, -9)
            self.assertEqual(json.loads(path.read_bytes())["pack"], pack.name)
            self.assertEqual(list(read_rows(path)), expected)
        self.assertFalse(pack.exists())
        self.assertEqual(path.read_bytes(), json.dumps(expected, ensure_ascii=False, separators=(",", ":")).encode())

    def test_gateway_timeout_distinguishes_reply_from_delivery(self):
        timeout = "timeout after 180000 ms in q1-cli"
        self.assertEqual(delivery_failure(dict(reply=None, gateway_error=timeout)), "no final reply: " + timeout)
        row = dict(reply="complete", gateway_error=timeout)
        self.assertEqual(delivery_failure(row), "delivery unfinished after final reply: " + timeout)
        row["delivery_error"] = "gateway rejected export"
        self.assertEqual(delivery_failure(row), "gateway rejected export")

    def test_stopped_batch_distinguishes_sent_and_unsubmitted_sessions(self):
        from q1.session_clocks import session_durations
        clock = self.root / "session-clock.log"
        clock.write_text("0 sent 10\n-1 stopped 30\n")
        timeout = "timeout after 2000 ms in q1-cli"
        rows = [dict(id=i, reply=None, gateway_error=timeout) for i in range(2)]
        for row in rows:
            row["reason"] = delivery_failure(row)
        session_durations(clock, rows)
        self.assertEqual([row["session_status"] for row in rows], ["incomplete", "not_submitted"])
        self.assertEqual([row["reason"] for row in rows],
                         ["no final reply: " + timeout, "no recorded session submission: " + timeout])
        self.assertEqual(rows[1]["reason"], delivery_failure(rows[1]))

    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.bundle = self.root / "bundle"
        self.kernel = self.root / "kernel"
        self.kernel.write_bytes(b"fixture")
        checker = (b"import pathlib, sys\n"
                   b"ok = pathlib.Path(sys.argv[1]).read_bytes() == b'3'\n"
                   b"print('accepted' if ok else 'FAILED check::sum - expected 3')\n"
                   b"sys.exit(0 if ok else 23)\n")
        self.digest = write_checker_bundle(self.bundle, "reference_solution", outputs=["/app/answer"], checker=checker)
        self.pack = gateway.validate(self.bundle, self.digest)
        self.blobs = self.bundle / "blobs"

    def test_gateway_shell_uses_the_same_private_home_as_the_native_replay(self):
        directory = self.root / "shell"
        digest = write_checker_bundle(directory, "reference_solution", outputs=["/app/answer"],
                                      command='printf "%s\\n" "$HOME"; HOME=/other; printf "%s\\n" "$HOME"')
        pack = gateway.validate(directory, digest)
        blobs = directory / "blobs"
        task = BundleTask(participant(pack, blobs), None, None, None)
        with patch("q1.task_protocol.declaration", return_value={"workdir": str(self.root)}):
            plan = gateway.encode(task, pack, blobs)
        tool, (command, *_) = plan["guest"][0][1]
        self.assertEqual(tool, "shell_run")
        for env in ({}, {"HOME": "/host"}):
            with self.subTest(env=env):
                result = subprocess.run(["/bin/sh", "-c", command], env=env, capture_output=True, check=True)
                self.assertEqual(result.stdout, b"/tmp\n/other\n")

    def test_reference_foreground_yield_keeps_the_command_and_its_deadline(self):
        directory = self.root / "foreground"
        digest = write_checker_bundle(directory, "reference_solution", outputs=["/app/answer"],
                                      command="sleep 0.1 && printf 3 > /app/answer")
        pack = gateway.validate(directory, digest)
        blobs = directory / "blobs"
        task = BundleTask(participant(pack, blobs), None, None, None)
        legacy = gateway.encode(task, pack, blobs, 25, 90_000)
        separate = gateway.encode(task, pack, blobs, 25, 90_000, separate_shell_deadlines=True)
        self.assertNotIn("terminal_observations", legacy)
        self.assertEqual(separate.get("terminal_observations"), ["0/1"])
        self.assertEqual(separate["guest"], legacy["guest"])
        self.assertEqual(separate["guest"][0][1][1][1:], [25, 60_000, True])
        self.assertEqual(separate["round_sha256"], legacy["round_sha256"])

    def replay(self, name, inspect, *, answer=b"3", translated=False, broken_sidecar=False, repeat_reply=False):
        root = self.root / name
        task = BundleTask(participant(self.pack, self.blobs), None, None, None)
        proof = dict(message="m", input="new", round=1, state="missing_delivery",
                     delivery_reason="missing_ordinary_path")
        system = "別の役割" if translated else "You are the steward"
        title = ("Titre sans identifiant" if translated else
                 "User message message_a\nOld input web-input_" + "a" * 32 + ", worker Agent agent_" + "b" * 32 +
                 ". Model service connection interrupted or timeout.\nAvailable workers: 1")
        feedback = "欠落" if translated else "First call work.declare_delivery"
        bodies = [[dict(role="system", content=system), dict(role="user", content=title)],
                  [dict(role="tool", tool_call_id="op", content="3"), dict(role="user", content=feedback)]]

        @contextmanager
        def recorded_peer(directory, scratch, mode, *unused, on_request, file_plans, **options):
            rec = fixed_gateway.Recorder(directory / "model", fixed_gateway.Provider(fixed_gateway.MODEL, {}))
            plan = json.loads(file_plans.read_bytes())["sum"]
            yield 1, rec
            # Unordered encoder records pass through the real collector and request observer.
            calls = [dict(ordinal=i + 5, start_ns=10 + i) for i in (1, 0)]
            lines(scratch / "worker.tape", calls)
            with (scratch / "worker.requests").open("wb") as stream:
                for i in (1, 0):
                    raw = json.dumps(dict(messages=bodies[i])).encode()
                    stream.write(struct.pack("!QI", i + 5, len(raw)) + raw)
            worker = dict(begin_ns=11, message="m", input="new")
            if answer is None:
                worker = dict(begin_ns=11, fixed_divergence=proof)
            lines(directory / "provider.jsonl", [worker, dict(begin_ns=10, role="steward")])
            lines(directory / "delay.jsonl", [
                dict(message="m", mode=mode, start_ns=10+i, target_ns=[0], logical_round=i,
                     script_sha256=plan["sha256"], logical_sha256=plan["round_sha256"][i],
                     logical_tokens=max(1, (plan["logical_bytes"][i]+3)//4),
                     status="upstream_error" if answer is None and i == 1 else "complete")
                for i in ((0, 1, 1) if repeat_reply else (0, 1))])
            fixed_gateway.collect(rec, scratch, on_request, mode)
            if repeat_reply:
                rec.calls.append(dict(rec.calls[-1], ordinal=len(rec.calls)))

        def guest(tasks, seed, config, *, env, public_outputs, **options):
            self.assertEqual(tasks, [task])
            self.assertNotIn("GATEWAY_TRACE", config.read_text())
            trace = [dict(kind="handoff", message="m", input="old"),
                     dict(kind="failure", message="m", input="old", reason="OutputLimit"),
                     dict(kind="handoff", message="m", input="new")]
            project = ("import {writeHandoffCauses} from './tests/q1/guest.mjs';"
                       "await writeHandoffCauses(JSON.parse(process.argv[1]), JSON.parse(process.argv[2]))")
            spec = dict(env=env, public_outputs=str(public_outputs))
            subprocess.run(["node", "--input-type=module", "-e", project, json.dumps(spec), json.dumps(trace)],
                           cwd=gateway.ROOT, check=True)
            sidecar = root / "handoff-causes.json"
            self.assertEqual(sidecar.exists(), inspect)
            if broken_sidecar:
                sidecar.write_text("[")
            row = dict(id=0, task="sum", message="m", start_ns=1, end_ns=20)
            exported = dict(id=0)
            if answer is None:
                row["fixed_divergence"] = proof
            else:
                work = root / "app"
                work.mkdir()
                (work / "answer").write_bytes(answer)
                data = workspace_archive.capture({"/app": work}, task.delivery_paths)
                sha = hashlib.sha256(data).hexdigest()
                row.update(answer_sha256=sha, file=dict(sha256=sha))
                exported["file"] = dict(path="app/answer", bytes=len(data), sha256=sha,
                                        base64=base64.b64encode(data).decode())
            public_outputs.write_text(json.dumps([exported]))
            return [row]

        def local_checker(task, restored, stdout, stderr):
            script = self.blobs / self.pack["oracle"]["/tests/test_outputs.py"]
            checked = subprocess.run([sys.executable, "-B", script, restored / "app/answer"], stdout=stdout, stderr=stderr)
            stdout.seek(0)
            return checked.returncode == 0, stdout.read().decode().strip()

        args = SimpleNamespace(bundle=self.bundle, sha256=self.digest, out=root, kernel=self.kernel,
                               tool_volume=None, width=1, delay="none", timeout=2, collect_only=True)
        with (patch.dict(os.environ, {"Q1_REQUEST_SHAPES": str(int(inspect)), "AGENT_OS_CHECKERS": "1"}),
              patch.object(gateway, "gateway_material", return_value=({}, None)),
              patch.object(gateway, "fixed_endpoint", recorded_peer), patch.object(gateway, "guest_batch", guest),
              patch.object(BundleTask, "check_workspace", autospec=True, side_effect=local_checker) as checker):
            capture_rc = gateway.replay(args, self.pack, task)
            self.assertEqual(capture_rc, int(repeat_reply or answer is None))
            # A divergent trace fails collection, but offline diagnosis of its
            # preserved rows must still explain the missing ordinary path.
            status = capture_rc if repeat_reply else gateway.grade_capture(args, task)
        trial = json.loads((root / ("capture.json" if repeat_reply else "trial.json")).read_bytes())
        self.assertEqual((trial["actual_http"], trial["expected_http"]), (3 if repeat_reply else 2, 2))
        shape = root / "request-shapes.jsonl"
        self.assertEqual(shape.exists(), inspect)
        shapes = [json.loads(line) for line in shape.read_text().splitlines()] if inspect else []
        if inspect:
            self.assertEqual([s["request"] for s in shapes], [0, 1])
        return status, checker.call_count, trial, shapes

    def test_collect_only_records_rejected_wire_count(self):
        rc, checks, capture, _ = self.replay("repeat-reply", False, repeat_reply=True)
        self.assertEqual((rc, checks), (1, 0))
        self.assertEqual(capture["status"], "failed")
        self.assertIn("3 HTTP requests", capture["reason"])
        self.assertIn("2 registered replies", capture["reason"])
        self.assertEqual(capture["control_requests"], 0)
        self.assertEqual(len(capture["rows"]), 1)

    def test_diagnostics_preserve_replay_checker_work_and_failures(self):
        for name, answer, expected_status, checks in [("pass", b"3", 0, 1), ("reject", b"4", 1, 2), ("missing", None, 1, 0)]:
            with self.subTest(name=name):
                off = self.replay(name + "-off", False, answer=answer)
                on = self.replay(name + "-on", True, answer=answer)
                self.assertEqual(off[:2], (expected_status, checks))
                self.assertEqual(on[:2], off[:2])
                for file in ("model/calls.json", "logical-plans.json", "delay.jsonl", "tool-results.jsonl", "gateway-outputs.json"):
                    self.assertEqual((self.root / (name+"-on") / file).read_bytes(), (self.root / (name+"-off") / file).read_bytes())
                self.assertEqual(on[2].get("reason"), off[2].get("reason"))
                reason = on[2]["rows"][0]["reason"]
                self.assertEqual(reason, off[2]["rows"][0]["reason"])
                self.assertEqual(reason, {"pass": "accepted", "reject": "FAILED check::sum - expected 3",
                                          "missing": "fixed final reply at round 1: missing_ordinary_path"}[name])
                self.assertEqual([s["reassignment_cause"] for s in on[3]], ["unknown", "output_limit"])
                self.assertEqual([s["delivery_reason"] for s in on[3]], ["unknown", "missing_ordinary_path" if answer is None else "unknown"])

    def test_wording_and_optional_evidence_errors(self):
        _, _, _, original = self.replay("original", True, answer=None)
        _, _, _, translated = self.replay("translated", True, answer=None, translated=True)
        for key in ("reassignment_cause", "delivery_reason"):
            self.assertEqual([s[key] for s in original], [s[key] for s in translated])
        self.assertNotEqual(original[0]["last_content_sha256"], translated[0]["last_content_sha256"])
        status, checks, result, shapes = self.replay("broken", True, broken_sidecar=True)
        self.assertEqual((status, checks), (0, 1))
        self.assertIn("handoff-causes.json", result["request_shape_errors"][0])
        self.assertEqual([s["reassignment_cause"] for s in shapes], ["unknown", "unknown"])

    def test_ambiguous_requests_and_incomplete_observations(self):
        handoff = dict(message="a", previous_input="old", input="new", cause="transport")
        calls = [dict(ordinal=i, start_ns=stamp) for i, stamp in enumerate([10, 10, 20, 30, 40])]
        for invalid in (False, True):
            with self.subTest(invalid=invalid):
                root = self.root / str(invalid)
                root.mkdir()
                (root / "handoff-causes.json").write_text(json.dumps([handoff]))
                rows = [dict(message="a", input="new", begin_ns=t) for t in (10, 20, 20, 40)]
                rows.append(dict(message="b", input="new", begin_ns=30))
                if invalid:
                    rows.append(["truncated observation"])
                lines(root / "provider.jsonl", rows)
                shapes = {i: dict(request=i, delivery_reason="unknown", reassignment_cause="unknown")
                          for i in range(len(calls))}
                errors = gateway.write_request_shapes(root, shapes, calls)
                self.assertEqual(bool(errors), invalid)
                self.assertEqual([s["reassignment_cause"] for s in shapes.values()],
                                 ["unknown"] * 4 + ["unknown" if invalid else "transport"])
