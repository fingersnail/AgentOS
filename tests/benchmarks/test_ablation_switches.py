import unittest
from types import SimpleNamespace
from unittest.mock import patch

from benchmarks.ablation import switches_match
from q1.proxy import guest_switches


class SwitchEvidenceTest(unittest.TestCase):
    def test_disturbed_replacement_preserves_a_failed_check(self):
        from bench import run_series
        from benchmarks.core import measurement_gap

        args = SimpleNamespace(warmup=0, repeat=1, seed=17, medium="disk", sparse=False)
        entries = [(SimpleNamespace(name=name, case="comparison", variant=name, switches={}, entry=name), {})
                   for name in ("full", "variant")]

        def observe(spec, params, args, trial, unavailable):
            trial["quality"] = {"d71": {"causes": [{"criterion":"host-load1"}]}}
            if spec.variant == "variant":
                trial.update(status="FAIL", reason="measured state differs")
            else:
                trial.update(status="PASS", metrics={"count": [1]})

        control, variant = run_series(entries, args, {}, observe=observe)
        self.assertEqual(control["status"], "PENDING")
        self.assertEqual((variant["status"], variant["reason"]), ("FAIL", "measured state differs"))
        self.assertEqual(variant["invalid_trial"]["attempt"], 1)
        self.assertEqual(measurement_gap([control, variant], 1), "variant: FAIL measured state differs")
        for point in (control, variant):
            self.assertEqual(point["trials"], [])
            self.assertEqual([r["d71_excluded"] for r in point["retries"]], [False, True])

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
