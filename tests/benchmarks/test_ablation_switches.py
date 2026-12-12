import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import patch

from benchmarks.ablation import switches_match
from q1.proxy import guest_switches


class SwitchEvidenceTest(unittest.TestCase):
    def test_trace_ablation_uses_the_same_measurement_capacity_on_every_arm(self):
        from bench_q1 import trace_trial

        plan = dict(copies=[], groups={}, route_plan_sha256="registered")
        with TemporaryDirectory() as tmp:
            for variant in ("full", "no-wait", "no-context", "no-model"):
                with self.subTest(variant=variant):
                    args = SimpleNamespace(ablate=True, kernel=None, trace_limit=1, timeout=2)
                    with patch("bench_q1.guest_trace", return_value={"status": "TIMEOUT"}) as guest:
                        row = trace_trial(args, None, plan, "guest", variant, Path(tmp), None)
                    self.assertEqual(guest.call_args.args[3]["MEASURE_RING_CAPACITY"], 4096)
                    self.assertEqual(row["measure_ring_capacity_per_cpu"], 4096)

    def test_busy_pair_runs_once_and_preserves_a_failed_check(self):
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
        self.assertEqual(control["status"], "PASS")
        self.assertEqual((variant["status"], variant["reason"]), ("FAIL", "measured state differs"))
        self.assertEqual(variant["invalid_trial"]["attempt"], 0)
        self.assertEqual(measurement_gap([control, variant], 1), "variant: FAIL measured state differs")
        for point in (control, variant):
            self.assertEqual(len(point["trials"]), 1)
            self.assertEqual(point["retries"], [])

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
