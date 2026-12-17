"""Source comparison must not infer completeness from equal counts or between-arm parity."""

import base64
import hashlib
import json
import tempfile
import unittest
import zlib
from pathlib import Path
from unittest.mock import Mock, patch

from campaigns.rebuttal.replay_events import (
    audit,
    compare_output,
    guest,
    guest_controls,
    native_actions,
    observations,
    streams,
    trace,
)
from campaigns.rebuttal.replay_work import digest
from q1 import linux_wire, shell_controls
from q1.bundle_compare import native_delivery


def response(i, start):
    return {
        "status": "complete",
        "start_ns": start,
        "logical_round": i,
        "logical_sha256": f"r{i}",
        "script_sha256": "script",
        "session": 0,
        "request_sha256": f"q{i}",
        "mode": "uniform",
        "seed": 5,
        "origin_sha256": f"w{i}",
        "forwarded_sha256": f"w{i}",
    }


class EventComparisonTest(unittest.TestCase):
    def test_completed_preview_is_a_read_only_native_continuation(self):
        plan = dict(execution="native-tools", terminal_observations=["0/0"], guest=[[["native_run", []]]],
                    shell_previews={"0/0": dict(preview_bytes=1, total_bytes=3, exit_code=0)})
        output = "native-output_" + "a"*32
        first = dict(activity="native-job_" + "a"*32, output=output, version=1, state="completed",
                     exit_code=0, offset=0, next_offset=1, total_bytes=3, stream="stdout+stderr",
                     text="x", truncated=True)
        tail = dict(first, offset=1, next_offset=3, text="yz", truncated=False)

        def run(first=first, tail=tail, wait=False):
            records = {}

            def record(number, name, job):
                records[name] = {"result": json.dumps(job)}
                return dict(job, source=name, number=number, round=0, index=0,
                            page_sha256=hashlib.sha256(job["text"].encode()).hexdigest())

            control = dict(record(0, "file_m_0_0", first), id="wait_m_0_0_0", kind="shell_output", wait=wait)
            wire = [response(0, 1), dict(status="complete", start_ns=2, end_ns=3, shell_control=control,
                        target_ns=[0], origin_sha256="same", forwarded_sha256="same"),
                    dict(response(1, 5), shell_terminals=[record(1, control["id"], tail)])]
            return shell_controls.logical_calls(wire, "message_m", plan, records)

        turns, proof = run()
        self.assertEqual([c["logical_round"] for c in turns], [0, 1])
        self.assertEqual(proof, dict(count=1, output_bytes=2, wait_ns=2))
        for args in [dict(wait=True), dict(first=dict(first, exit_code=1)),
                     dict(first=dict(first, next_offset=2, text="xy")),
                     dict(tail=dict(tail, next_offset=4, total_bytes=4, text="yzz"))]:
            with self.subTest(args=args), self.assertRaises(ValueError):
                run(**args)
        for name, value in [("execution", None), ("guest", [[["shell_run", []]]]), ("shell_previews", {})]:
            with self.subTest(name=name), patch.dict(plan, {name: value}), self.assertRaises(ValueError):
                run()

    def test_gateway_pages_require_the_same_process_and_terminal_bytes(self):
        plan = {"sha256": "script", "terminal_observations": ["0/0", "1/0"]}
        records = {}

        def page(turn, final):
            stem = f"m_{turn}_0"
            text = "b" if final else "a"
            item = {
                "activity": turn,
                "output": "stdout",
                "stream": "stdout+stderr",
                "version": int(final),
                "text": text,
                "state": "completed" if final else "running",
                "exit_code": 0 if final else None,
                "offset": int(final),
                "next_offset": int(final) + 1,
                "total_bytes": int(final) + 1,
                "truncated": False,
            }
            name = f"wait_{stem}_0" if final else f"file_{stem}"
            records[name] = {"call": name, "result": json.dumps(item)}
            return dict(
                item,
                source=name,
                round=turn,
                index=0,
                number=int(final),
                page_sha256=hashlib.sha256(text.encode()).hexdigest(),
            )

        def control(turn):
            read = dict(page(turn, False), kind="shell_output", id=f"wait_m_{turn}_0_0", wait=True)
            return {
                "status": "complete",
                "script_sha256": "script",
                "start_ns": turn * 4 + 2,
                "end_ns": turn * 4 + 3,
                "target_ns": [0],
                "shell_control": read,
                "origin_sha256": "same",
                "forwarded_sha256": "same",
            }

        wire = [
            response(0, 1),
            control(0),
            dict(response(1, 5), shell_terminals=[page(0, True)]),
            control(1),
        ]

        def check():
            pages = {}
            wanted = shell_controls.page_ids({"message_m": wire})
            for item in records.values():
                shell_controls.remember_page(item, wanted, pages)
            providers = [dict(e, sequence=e["logical_round"]) for e in wire if "logical_round" in e]
            row = observations(
                {"script": "script", "rounds": ["r0", "r1", "r2"]},
                0,
                wire,
                providers,
                False,
            )
            guest_controls(row, wire, "message_m", plan, pages)
            return row["counters"], row["first"]

        counts, first = check()
        self.assertEqual(first, (1, "missing terminal return for issued shell control"))
        self.assertEqual(
            (
                counts["linked_controls"],
                counts["open_controls"],
                counts["missing_terminals"],
            ),
            (1, 1, 1),
        )
        # A real expiry can be echoed in a rejected request without a
        # logical response. The activity and bytes must still match.
        rejected = dict(start_ns=9, status="error", stage="fixed gateway", transport_error=False,
                        forwarded_frames=0, reason="shell job ended in state timed_out")
        wire.extend([rejected, dict(rejected, start_ns=10, reason="worker assignment rejected")])
        counts, first = check()
        self.assertEqual((counts["terminal_timeouts"], counts["open_controls"]), (0, 1))
        self.assertEqual(first, (1, "request rejected before shell terminal was verified"))
        name = page(1, True)["source"]
        job = dict(json.loads(records[name]["result"]), state="timed_out", exit_code=None)
        records[name]["result"] = json.dumps(job)
        counts, first = check()
        self.assertEqual(first, (1, "shell job timed out"))
        self.assertEqual((counts["linked_controls"], counts["terminal_timeouts"]), (2, 1))
        self.assertEqual((counts["open_controls"], counts["missing_terminals"]), (0, 0))
        self.assertEqual((counts["responses"], counts["missing"], counts["request_errors"]), (2, 1, 2))
        for bad in ({"activity": 0}, {"offset": 0}, {"text": ""}, {"bytes": 1}, {"state": "completed"}):
            with self.subTest(bad=bad):
                records[name]["result"] = json.dumps(job | bad)
                counts, first = check()
                self.assertEqual((counts["terminal_timeouts"], counts["control_conflicts"]), (0, 1))
                self.assertEqual((counts["missing_terminals"], counts["open_controls"]), (1, 1))
        del wire[-2:]
        wire.append(dict(response(2, 9), shell_terminals=[page(1, True)]))
        counts, first = check()
        self.assertIsNone(first)
        self.assertEqual((counts["responses"], counts["linked_controls"]), (3, 2))
        wire[-1]["shell_terminals"][0]["page_sha256"] = "changed"
        counts, first = check()
        self.assertEqual((counts["control_conflicts"], first[0]), (1, 1))
        wire[1]["script_sha256"] = "wrong"
        self.assertEqual(check()[1], (0, "shell control belongs to another script"))

    def test_projected_tool_identity_and_turns(self):
        plan = {"linux": ["first", "second"]}
        row = observations({"script": "s", "rounds": []}, 0, [], [], True)
        peer = {"tools": [["mcp__session", "python"], [None, "Bash"]]}
        native_actions(row, plan, {"interpreter": "resident"}, peer, [])
        self.assertEqual(row["first"], (1, "different native action"))
        self.assertEqual(row["counters"]["wrong_action_rounds"], 1)
        peer["tools"] = [[None, "exec_command"]]
        native_actions(row, plan, {"interpreter": "default", "cli": "codex"}, peer, [])
        self.assertEqual(row["counters"]["missing_actions"], 1)

    def test_native_read_continuity_and_physical_order(self):
        plan = {"linux": ["run"], "terminal_observations": [0]}
        page = {
            "round": 0,
            "activity": "7",
            "offset": 0,
            "next_offset": 1,
            "page_sha256": "01" * 32,
            "result_sha256": "02" * 32,
            "result_bytes": 1,
        }
        control = dict(
            page,
            source="call_0",
            state="running",
            exit_code=None,
            kind="write_stdin",
            id="call_1",
            arguments={"session_id": 7, "chars": "", "yield_time_ms": 5000},
        )
        end = dict(
            page,
            source="call_1",
            state="completed",
            exit_code=0,
            since_control_ns=1,
            offset=1,
        )
        peer = {
            "tools": [[None, "exec_command"]],
            "polls": 1,
            "shell_controls": [control],
            "shell_terminals": [end],
        }
        batch = {"interpreter": "default", "cli": "codex"}
        wire = [
            response(0, 1),
            {"status": "complete", "start_ns": 2, "shell_control": control},
            response(1, 3),
        ]

        def check():
            row = observations({"script": "script", "rounds": []}, 0, [], [], True)
            native_actions(row, plan, batch, peer, wire)
            return row["counters"]

        self.assertEqual(check()["linked_controls"], 1)
        # The adapter records a completed nonzero terminal before rejecting
        # the request. Its reads can be linked even though replay must fail.
        success = wire.pop()
        end["exit_code"] = 1
        error = "native adapter process exited 1"
        peer["errors"] = [error]
        rejected = {"status": "error", "reason": error, "start_ns": 3}
        wire.append(rejected)
        with self.assertRaises(ValueError):
            linux_wire.verify_controls(dict(peer, pending_tool_polls=1), plan)
        row = observations({"script": "script", "rounds": ["r0", "r1"]}, 0, wire, [], True)
        native_actions(row, plan, batch, peer, wire)
        self.assertEqual(row["first"], (0, error))
        for key, expected in (("linked_controls", 1), ("control_conflicts", 0),
                              ("native_tool_errors", 1), ("request_errors", 1)):
            self.assertEqual(row["counters"][key], expected)
        for item, key, value in ((rejected, "reason", "different"), (rejected, "start_ns", 1),
                                 (peer, "errors", []), (end, "state", "running"),
                                 (end, "source", "call_3"), (end, "offset", 0),
                                 (end, "exit_code", True), (peer, "shell_terminals", [])):
            original = item[key]
            item[key] = value
            with self.subTest(key=key):
                self.assertEqual(check()["control_conflicts"], 1)
                self.assertEqual(check()["linked_controls"], 0)
            item[key] = original
        wire[-1] = success
        del peer["errors"]
        end["exit_code"] = 0
        wire[1]["start_ns"] = 4
        self.assertEqual(check()["result_order"], 1)
        self.assertEqual(check()["linked_controls"], 0)
        wire[1]["shell_control"] = dict(control, activity="8")
        self.assertEqual(check()["control_conflicts"], 1)
        wire[1]["shell_control"] = control
        wire[1]["start_ns"] = 2
        end["offset"] = 0
        self.assertEqual(check()["control_conflicts"], 1)
        end["offset"] = 1
        peer["shell_controls"].append(dict(control, round=1, source="call_2", id="call_3"))
        peer["polls"] = 2
        wire.append(
            {
                "status": "complete",
                "start_ns": 4,
                "shell_control": peer["shell_controls"][1],
            }
        )
        plan.update(linux=["run", "run"], terminal_observations=[0, 1])
        peer["tools"] *= 2
        row = observations({"script": "script", "rounds": []}, 0, [], [], True)
        native_actions(row, plan, batch, peer, wire)
        self.assertEqual(row["first"][0], 1)

    def test_equal_length_replacement_and_reordering(self):
        calls = [response(0, 3), response(0, 1), response(2, 5)]
        calls[-1]["logical_sha256"] = "another"
        counts, first, *_ = trace(["r0", "r1", "r2"], calls, "script")
        self.assertEqual(first, (0, "duplicate"))
        self.assertEqual((counts["duplicates"], counts["wrong"], counts["missing"]), (1, 1, 1))
        counts, first, *_ = trace(["r0", "r1"], [response(0, 2), response(1, 1)], "script")
        self.assertEqual(first, (1, "out of order"))
        self.assertEqual(counts["out_of_order"], 2)

    def test_retries_and_gaps_do_not_shift_later_turns(self):
        expected = ["r0", "r1", "r2", "r3"]
        calls = [response(i, t) for t, i in enumerate([0, 0, 1, 3])]
        counts, first, steps, *_ = trace(expected, calls, "script")
        self.assertEqual(first, (0, "duplicate"))
        self.assertEqual((counts["responses"], counts["duplicates"], counts["missing"]), (4, 1, 1))
        self.assertEqual([s["logical_round"] for s in steps], [0, 0, 1, 3])
        self.assertEqual(counts["out_of_order"], 0)
        calls.append(response(2, 4))
        counts, *_ = trace(expected, calls, "script")
        self.assertEqual((counts["duplicates"], counts["out_of_order"]), (1, 2))

    def test_gateway_retry_checks_each_offer_against_its_source_turn(self):
        folder = Path("gateway")
        src = dict(task="demo", script="script", rounds=["r0", "r1"], actions=[[{}], []], bundle="bundle")
        plan = dict(
            sha256="script", round_sha256=src["rounds"], rounds=src["actions"], guest=[[["file_write", []]], []]
        )
        receipts = {
            folder / "logical-plans.json": {"demo": plan},
            folder / "capture.json": {"bundle_sha256": "bundle", "rows": [{"id": 0, "message": "m"}]},
        }
        seal = Mock()
        seal.read.side_effect = receipts.__getitem__
        wire = [dict(response(i, t), message="m") for t, i in enumerate([0, 0, 1])]
        offers = [
            dict(e, index=0, sequence=e["logical_round"], tools=["file_write"] if e["logical_round"] == 0 else [])
            for e in wire
        ]
        results = {"m": {(0, 0): dict(content="ok", turns={1}, conflict=False)}}
        with (
            patch("campaigns.rebuttal.replay_events.lines", side_effect=[offers, wire, offers, wire]),
            patch("campaigns.rebuttal.replay_events.feedback", return_value=results),
        ):
            rows, *_ = guest(seal, folder, src, 1)
            self.assertEqual(rows[0]["first"], (0, "duplicate"))
            c = rows[0]["counters"]
            self.assertEqual((c["observed_tools"], c["result_ids"], c["wrong_action_rounds"]), (2, 1, 0))
            offers[1]["tools"] = ["shell_run"]
            rows, *_ = guest(seal, folder, src, 1)
            self.assertEqual(rows[0]["counters"]["wrong_action_rounds"], 1)

    def test_native_provider_completion_order_is_independent_of_request_order(self):
        src = {"rounds": ["r0", "r1"], "script": "script"}
        plan = dict(rounds=[{}, {}], sha256="script", round_sha256=src["rounds"], logical_bytes=[4, 4])
        wire = [dict(response(i, i + 1), task="demo", logical_tokens=1, target_ns=[1]) for i in (0, 1)]
        replies = [dict(wire[i], wire_sha256=f"w{i}") for i in (1, 0)]
        output = dict(base64="", sha256=hashlib.sha256(b"").hexdigest())
        session = dict(task="demo", completed=True, model_calls=2, file_rounds=replies, original_check=output)

        def delivery():
            return native_delivery("cell", "demo", 0, session, wire, plan, plan)

        self.assertIsNone(observations(src, 0, wire, replies, True)["first"])
        self.assertEqual(delivery(), (2, output["sha256"]))
        self.assertEqual([r["logical_round"] for r in replies], [1, 0])
        for change in (dict(wire_sha256="bad"), dict(logical_round=0), dict(logical_round=True)):
            with self.subTest(change=change), patch.dict(replies[0], change):
                self.assertGreater(observations(src, 0, wire, replies, True)["counters"]["provider_disagreements"], 0)
                with self.assertRaisesRegex(ValueError, "different reply"):
                    delivery()
        wire[0]["start_ns"] = 3
        self.assertEqual(observations(src, 0, wire, replies, True)["counters"]["out_of_order"], 2)
        with self.assertRaisesRegex(ValueError, "different reply"):
            delivery()

    def test_controls_and_failed_requests_are_not_logical_turns(self):
        calls = [
            response(0, 1),
            {"start_ns": 2, "status": "complete", "shell_control": {"id": "read"}},
            {"start_ns": 3, "status": "error", "native_interpreter_error": {"logical_round": 0, "exit_code": 124}},
            response(9, 4),
        ]
        c, first, _, delay, seed = trace(["r0", "r1"], calls, "script")
        self.assertEqual(first, (0, "request error (exit 124)"))
        self.assertEqual(
            (c["requests"], c["responses"], c["controls"], c["extra"], c["request_errors"]), (4, 1, 1, 1, 1)
        )
        self.assertEqual((delay, seed), (["uniform"], ["5"]))

    def test_native_provider_bytes_and_session_payload_are_separate_observations(self):
        src = {"rounds": ["r0"], "script": "script", "outputs": {(0, 0): b"hello"}}
        event = response(0, 1)
        row = observations(src, 0, [event], [dict(event, wire_sha256="changed")], True)
        self.assertEqual(row["counters"]["provider_disagreements"], 1)
        step = {"ordinal": 0, "operation": 0, "session": 88, "wait_ms": 30}
        plan = {"recorded_sessions": {"0/0": step}}
        receipt = dict(
            step,
            script="script",
            output_bytes=5,
            output_sha256=hashlib.sha256(b"hello").hexdigest(),
            output_zlib_base64=base64.b64encode(zlib.compress(b"hello")).decode(),
        )
        compare_output(row, "0/0", receipt, plan, src)
        self.assertEqual((row["counters"]["output_checks"], row["counters"]["output_differences"]), (1, 0))
        with self.assertRaisesRegex(ValueError, "Invalid output"):
            compare_output(row, "0/0", dict(receipt, output_bytes=1), plan, src)

    def test_output_shift_is_distinct_from_changed_or_partial_streams(self):
        plan = {"recorded_sessions": {f"{i}/0": {"session": 1, "ordinal": i, "operation": 0} for i in range(2)}}
        src = {"outputs": {(0, 0): b"", (1, 0): b"ok"}}
        for output, result in (
            ([b"ok", b""], "shifted_streams"),
            ([b"bad", b""], "different_streams"),
            ([b"ok"], "partial_streams"),
        ):
            row = observations({"rounds": [], "script": "script"}, 0, [], [], False)
            row["session_bytes"] = {(i, 0): b for i, b in enumerate(output)}
            streams(row, plan, src)
            self.assertEqual(row["counters"][result], 1)
            self.assertNotIn("session_bytes", row)

    def test_sealed_partial_lane_maps_by_provider_and_deduplicates_history(self):
        with tempfile.TemporaryDirectory() as tmp:
            cell = Path(tmp) / "E6/model-io-demo-1-1"
            root = cell / "raw"
            src = {
                "task": "demo",
                "script": "script",
                "rounds": ["r0", "r1"],
                "actions": [[{}], []],
                "bundle": "bundle",
            }
            suffix = "a" * 32
            message = "message_" + suffix
            for side in ("off", "on"):
                folder = root / side / "data"
                (folder / "model").mkdir(parents=True)
                plan = {
                    "sha256": "script",
                    "round_sha256": src["rounds"],
                    "rounds": src["actions"],
                    "guest": [[["file_write", []]], []],
                }
                (folder / "logical-plans.json").write_text(json.dumps({"demo": plan}))
                cap = {"bundle_sha256": "bundle", "rows": [{"id": 0, "message": None, "file": None}]}
                (folder / "capture.json").write_text(json.dumps(cap))
                wire = [dict(response(i, i), message=message) for i in range(2)]
                provider = [
                    dict(e, index=0, sequence=i, tools=["file_write"] if not i else []) for i, e in enumerate(wire)
                ]
                record = {"call": "file_" + suffix + "_0_0", "request": 0, "result": "ok"}
                for name, rows in (("delay", wire), ("provider", provider), ("tool-results", [record, record])):
                    (folder / (name + ".jsonl")).write_text("".join(json.dumps(x) + "\n" for x in rows))
                (folder / "model/calls.json").write_text(
                    json.dumps({"calls": [{"session": 0, "wire_request_sha256": "q1", "start_ns": 2}]})
                )
            seal = cell / "capture-seal.json"
            seal.write_text(
                json.dumps(
                    {
                        "files": {
                            str(p.relative_to(root)): [p.stat().st_mode, digest(p)]
                            for p in root.rglob("*")
                            if p.is_file()
                        }
                    }
                )
            )
            sides = list(audit(cell, digest(seal), {("demo", "A"): src}))
            self.assertEqual(len(sides), 2)
            for _, _, (rows, *unknown) in sides:
                self.assertEqual(unknown, [0, 0, 0])
                c = rows[0]["counters"]
                self.assertEqual((c["responses"], c["result_ids"], c["delivered"]), (2, 1, 0))
                self.assertIsNone(rows[0]["first"])
            (folder / "provider.jsonl").write_bytes(b"")
            with self.assertRaisesRegex(ValueError, "sealed receipt"):
                list(audit(cell, digest(seal), {("demo", "A"): src}))
