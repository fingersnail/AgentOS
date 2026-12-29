"""Checker self-tests with synthetic responses only. No package or VM invoked."""
import unittest
import json
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from cases import file, encode
from protocol_build import counts, PACKAGES
from protocol_cases import NESTED, matrix, WIRE, MIB, Probe
from protocol_check import Suite, before_commit, check, clean, compare, pages, stopped


def reply(**changes):
    return dict(dict(v=1, status=0, stdout_b64="", stderr_b64="",
                     writes={}, mkdirs={}, removes=[]), **changes)


class Protocol(unittest.TestCase):
    def test_boundaries(self):
        for pkg in PACKAGES:
            names = set()
            for test in matrix(pkg):
                self.assertNotIn(test.name, names)
                names.add(test.name)
                if test.name.startswith("wire-"):
                    self.assertEqual(len(test.body), int(test.name[5:]))
            self.assertTrue({f"wire-{MIB*WIRE[pkg]+i}" for i in (-1, 0, 1)} <= names)
            self.assertTrue({"missing-dirs", "alias", "mode", "binary", "unknown", "delta"} <= names)

    def test_counter_evidence(self):
        with self.assertRaises(RuntimeError):
            counts("serde_json base64")
        with self.assertRaises(RuntimeError):
            clean({})
        report = ("  _R6base646Engine6encodeX:\n    Hash: 0x42\n    Function count: 3\n"
                  "  _R10serde_json3ser6to_vecX:\n    Function count: 0\n")
        self.assertEqual(counts(report)["encode"], 3)
        with self.assertRaises(ValueError):
            clean({"codec_entries": counts(report)})

    def test_discovery_and_raw_inputs_have_distinct_arms(self):
        def dispatch(binary, folder, kind, package, body, action, *args):
            folder.mkdir()
            paths = [] if "/work/leaf" in json.loads(body)["files"] else ["/work/leaf"]
            value = paths if kind == "discover" or action == "inputs" else reply(stdout_b64=encode(b"stage\ndone\n"))
            return value, dict(codec_entries=dict(json=0, base64=0)), dict(events=[])

        with TemporaryDirectory() as root, patch("protocol_check.run_one", dispatch):
            suite = Suite(Path(root), dict(old="baseline", new="candidate"), ["build"])
            suite.controls = True  # Synthetic run_one supplies the interval counts.
            suite.case("raw-inputs", suite.active, "inputs", "build", NESTED, "raw")
            self.assertEqual(suite.row["state"], "passed", suite.row.get("reason"))
            self.assertCountEqual([(v["kind"], v["action"]) for v in suite.row["arms"].values()],
                                  [("raw", "plain")] + 2 * [("raw", "inputs"), ("discover", "plain"), ("discover", "plain")])
            self.assertEqual(len({v["input_sha256"] for v in suite.row["arms"].values()}), 2)

    def test_equivalence(self):
        test = Probe("read", b"", {}, "match")
        ok = reply(writes={"/work/x": file(b"\xff", 0o600)})
        for changed in [None, reply(), dict(ok, status=1), dict(ok, stderr_b64=encode(b"x")),
                        dict(ok, writes={"/work/x": file(b"\xff", 0o644)})]:
            for old, raw in ((ok, changed), (changed, ok)):
                with self.assertRaises(ValueError):
                    compare("core", test, old, ok, raw, {})
        with self.assertRaises(ValueError):
            check("core", "none", reply(status=127))

    def test_omitted_byte_adapter_never_passes_or_hides_wire_failure(self):
        probe = Probe("read", b"", {}, "match")
        row = {}
        with self.assertRaisesRegex(RuntimeError, "not linked"):
            compare("core", probe, reply(), reply(), None, row, linked=False)
        with self.assertRaisesRegex(ValueError, "wire regression"):
            compare("core", probe, reply(), reply(status=1), None, row, linked=False)
        self.assertEqual(row["wire_diff"], ["status"])

    def test_projection(self):
        test = Probe("unknown", b"", {}, "match", "data rejects extension")
        err = reply(status=2, stderr_b64=encode(b"invalid request\n"))
        compare("data", test, err, err, reply(), {})
        with self.assertRaises(ValueError):
            compare("data", test, err, reply(), reply(), {})

    def test_precommit_excludes_later_polls(self):
        prefix = [["stat", "/work/b", 0]]
        control = dict(events=prefix+[["write", "/work/a", 1]], first_write_poll=4, polls=8)
        before_commit(control, dict(events=prefix+[["trigger", "", 4]]))
        for events in ([["trigger", "", 4]], prefix+[["trigger", "", 8]]):
            with self.assertRaises(ValueError):
                before_commit(control, dict(events=events))

    def test_cancel(self):
        h = dict(events=[], cancel=True, signal=False)
        stopped(reply(status=130), h)
        for out, hooks in [(reply(), h), (reply(status=130), dict(h, cancel=False)),
                           (reply(status=130), dict(h, events=[["write", "/work/a", 1]])),
                           (reply(status=130, removes=["/work/x"]), h)]:
            with self.assertRaises(ValueError):
                stopped(out, hooks)
        with self.assertRaises(ValueError):
            stopped(reply(status=130), h, signal=True)

    def test_sparse(self):
        with self.assertRaises(RuntimeError):
            pages(dict(events=[]), 8192)
        for events in [[["page", "0", 8192]], [["page", "4095", 2]],
                       [["page", "0", 1], ["attempt", "/work/catalog", 0]]]:
            with self.assertRaises(ValueError):
                pages(dict(events=events), 8192)
        self.assertEqual(pages(dict(events=[["page", "0", 4]]*2), 8192)["page_bytes"], 8)


if __name__ == "__main__":
    unittest.main()
