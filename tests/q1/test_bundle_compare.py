"""First-verdict and workload invariants. No live VM or checker."""

import hashlib
import json
import tempfile
import unittest
from itertools import product
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from q1 import bundle_compare as audit
from q1 import stage_terminal as stage


class Contract(unittest.TestCase):
    def test_check_binds_file_and_first_verdict(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "check.json"
            for payload in (b"one", b"two"):
                sha = hashlib.sha256(payload).hexdigest()
                row = dict(task="sample", upstream_commit=audit.COMMIT, output="result",
                           bytes=len(payload), sha256=sha, first=dict(passed=True), recheck=None)
                (path.parent / "result").write_bytes(payload)
                path.write_text(json.dumps(row))
                audit.checked_file(path, "sample", "result", sha)
                for change in (dict(task="other"), dict(upstream_commit="other"), dict(output="other"),
                               dict(sha256="other"), dict(bytes=4), dict(recheck=dict(passed=True)),
                               dict(first=dict(passed=False)), dict(first=dict(passed=True, checker_error=True))):
                    path.write_text(json.dumps(dict(row, **change)))
                    with self.subTest(change=change), self.assertRaises(ValueError):
                        audit.checked_file(path, "sample", "result", sha)
                path.write_text(json.dumps(row))
                (path.parent / "result").write_bytes(b"bad")
                with self.assertRaises(ValueError):
                    audit.checked_file(path, "sample", "result", sha)
                path.unlink()
                with self.assertRaises(FileNotFoundError):
                    audit.checked_file(path, "sample", "result", sha)

    def test_stage_and_reopening(self):
        args = SimpleNamespace(width=1, mode="A", pair=1, delay="none", sha256="input")
        pack = dict(task="sample", provider_source="reference")
        metrics = [dict(task="sample", width=1, source="reference", delay="none", round="round-1",
                        cli=c, scheduler=s, interpreter=i, bundle_sha256="input", comparison=audit.CONTRACT,
                        byte_equal=0, byte_different=1, clock_only=0, other_different=1, legacy_match=False)
                   for c, s, i in product(("codex", "claude"), ("off", "on"), ("default", "resident"))]
        with patch.object(stage, "compare", return_value=metrics):
            pair = stage.graded_pair(Path(), args, pack, {}, None)
            self.assertEqual(pair["comparison"], audit.CONTRACT)
            with self.assertRaises(ValueError):
                stage.graded_pair(Path(), args, dict(pack, task="other"), {}, None)
        with patch.object(stage, "compare", return_value=metrics[:-1]), self.assertRaises(ValueError):
            stage.graded_pair(Path(), args, pack, {}, None)
        for change in (dict(width=2), dict(cli="substitute")):
            altered = [dict(metrics[0], **change), *metrics[1:]]
            with patch.object(stage, "compare", return_value=altered), self.assertRaises(ValueError):
                stage.graded_pair(Path(), args, pack, {}, None)
        with patch.object(audit, "compare", return_value=metrics):
            copy = json.loads(json.dumps(pair))
            self.assertEqual(audit.recheck_pair(Path(), copy), metrics)
            copy["metrics"][0]["legacy_match"] = True
            with self.assertRaises(ValueError):
                audit.recheck_pair(Path(), copy)
