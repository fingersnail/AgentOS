import unittest
from unittest.mock import patch

from benchmarks.ablation import switches_match
from q1.proxy import guest_switches


class SwitchEvidenceTest(unittest.TestCase):
    def test_distinguishes_inactive_observers_from_missing_or_different_settings(self):
        requested = {"first": 1, "second": 0}
        self.assertTrue(switches_match({**requested, "observer": 0}, requested))
        for observed in (None, {"first": 1}, {**requested, "second": 1}, {**requested, "observer": 1}):
            with self.subTest(observed=observed):
                self.assertFalse(switches_match(observed, requested))

    def test_requested_instrumentation_needs_boot_evidence(self):
        with patch.dict("os.environ", {"AGENT_OS_TRACE_OBJECT_GROUPS": "1"}):
            requested = guest_switches({"first": 1})
        self.assertTrue(switches_match({"first": 1, "agentos.trace.object_groups": 1}, requested))
        self.assertFalse(switches_match({"first": 1, "agentos.trace.object_groups": 0}, requested))
