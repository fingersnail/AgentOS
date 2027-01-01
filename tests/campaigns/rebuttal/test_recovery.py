"""The registered recovery cell must use the pinned Linux peer, with no host retry."""
import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import campaign
import q1_motivation
from schedule import schedule


class RecoveryTest(unittest.TestCase):
    def plan(self, *extra):
        args = campaign.parse_args([
            "--native-tools", "--experiment", "E0", "--run-id", "test", "--slot", "1",
            "--kernel", "stock", "--probe-kernel", "probe", "--checker-image", "image",
            "--timeout", "7200", "--idle-timeout", "1800", *extra])
        return {key: arms for _, key, arms in schedule(args)}

    def test_registered_image_isolates_recovery_with_its_original_key_and_budget(self):
        expected = [("linux", [
            sys.executable, "-B", Path(campaign.__file__).with_name("linux_vm.py"),
            "--experiment", "E0", "--image", Path("image").resolve(), "--side", "recovery",
            "--timeout", "7200", "--repeat", "15"])]
        self.assertEqual(self.plan("--cell", "recovery"), {"recovery": expected})
        self.assertEqual(self.plan("--cell", "recovery-guest"), {"recovery-guest": expected})
        full = self.plan("--publication", "publication")
        self.assertEqual(list(full), ["waiting", "recovery", "population"])
        self.assertEqual(full["recovery"], expected)
        self.assertEqual(list(self.plan("--smoke")), ["waiting"])

    def test_loopback_denial_is_redacted_and_never_retried_outside_the_sandbox(self):
        failure = subprocess.CompletedProcess([], 1, "", "bwrap: loopback: Failed RTM_NEWADDR: "
                                             "Operation not permitted /private/address")
        with patch("shutil.which", return_value="/usr/bin/bwrap"), patch(
                "subprocess.run", return_value=failure) as launch:
            rows = q1_motivation.recovery(SimpleNamespace(seed=17, blocks=1, work=1, repeat=1))["recovery"]
        self.assertEqual([r["failure"] for r in rows], ["command", "dependency", "file"])
        self.assertEqual(launch.call_count, 3)
        for call, row in zip(launch.call_args_list, rows):
            self.assertIn("--unshare-all", call.args[0])
            self.assertNotIn("--share-net", call.args[0])
            self.assertEqual(row["status"], "FAIL")
            self.assertEqual(row["reason"], "isolated recovery exited 1 (sandbox loopback)")

    def test_missing_isolator_never_runs_the_worker(self):
        with patch("shutil.which", return_value=None), patch("subprocess.run") as launch:
            rows = q1_motivation.recovery(SimpleNamespace())["recovery"]
        launch.assert_not_called()
        self.assertEqual([row["status"] for row in rows], ["PENDING"])
