from contextlib import redirect_stderr
import csv
import io
import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from bench_scale import guest_memory_mib, host_times, main, report


class ScaleReportTest(unittest.TestCase):
    def test_memory_covers_retained_wakes_and_working_images(self):
        self.assertEqual(guest_memory_mib(10000, 24, 64, False), 256)
        self.assertEqual(guest_memory_mib(10000, 1024, 64, False), 768)
        self.assertGreater(guest_memory_mib(20000, 1024, 64, False), 768)
        self.assertGreater(guest_memory_mib(10000, 1024, 64, True), 768)
        self.assertEqual(guest_memory_mib(10, 1024, 64, False), 256)

    def test_run_fraction_weights_actual_runnable_time(self):
        sample = {"cpu": 2, "host_run": [{"vcpus": [
            {"run_ns": 60, "wait_ns": 20}, {"run_ns": 10, "wait_ns": 10}]}]}
        self.assertEqual(host_times(sample), (70, 30))
        sample["host_run"][0]["vcpus"][0]["wait_ns"] = None
        self.assertIsNone(host_times(sample))

    def test_each_seed_runs_once_and_resume_reuses_disturbed_trials(self):
        with TemporaryDirectory() as temp:
            out = Path(temp)
            elf = out / "kernel"
            elf.touch()
            args = ["bench_scale.py", "--elf", str(elf), "--out", str(out), "--smp", "1",
                    "--trials", "2"]

            remaining = {17: "disturbed", 18: "clean"}

            def sample(opt, cpu, fanout, mode, seed):
                return dict(seed=seed, quality=dict(status=remaining.pop(seed)))

            with patch("sys.argv", args), patch("bench_scale.report"), patch("bench_scale.metadata", return_value={}):
                with patch("bench_scale.trial", side_effect=sample):
                    main()
                with patch("bench_scale.trial", side_effect=AssertionError("resampled an existing trial")):
                    main()
            records = [json.loads(path.read_bytes()) for path in out.glob("trial-*.json")]
            self.assertCountEqual([(r["seed"], r["quality"]["status"]) for r in records],
                                  [(17, "disturbed"), (18, "clean")])

    def test_clean_trials_supply_their_own_wake_denominator(self):
        def write_trial(out, cpu, seed, quality, wakes, wait_ns):
            rows = [
                dict(kind="published", group=0, time_ns=10),
                dict(kind="wake", group=0, time_ns=20),
                dict(kind="service-window", group=0, wakes=wakes, published=1, service_ns=20),
                dict(kind="lock-profile", group=0, phase="drain", layer="frames", calls=wakes,
                     overlap=0, handoffs=1, wait_ns=wait_ns, held_ns=10),
            ]
            trial = dict(mode="locks", cpu=cpu, fanout=4, seed=seed, base=[], records=rows,
                         quality=dict(status=quality))
            (out / f"trial-c{cpu}-s{seed}.json").write_text(json.dumps(trial))

        def rows(path):
            with path.open() as stream:
                return list(csv.DictReader(stream))

        with TemporaryDirectory() as temp:
            out = Path(temp)
            write_trial(out, 2, 1, "clean", 2, 20)
            write_trial(out, 2, 2, "disturbed", 4, 100)
            write_trial(out, 8, 1, "disturbed", 2, 40)
            report(out)
            report(out, clean=True)
            coverage = {r["cpus"]: r for r in rows(out / "coverage.csv")}
            self.assertEqual((coverage["2"]["all"], coverage["2"]["clean"]), ("2", "1"))
            self.assertEqual((coverage["8"]["all"], coverage["8"]["clean"]), ("1", "0"))
            for directory, expected in [(out, {"2": 20, "8": 20}), (out / "clean", {"2": 10})]:
                values = {r["cpus"]: float(r["wait_ns_per_wake"]) for r in rows(directory / "contention.csv")
                          if r["phase"] == "total"}
                self.assertEqual(values, expected)

    def test_resume_requires_registered_workload_and_placement(self):
        with TemporaryDirectory() as temp:
            out = Path(temp)
            elf = out / "kernel"
            elf.touch()
            args = ["bench_scale.py", "--elf", str(elf), "--out", str(out), "--trials", "0"]
            host = out / "host.json"
            trial = out / "trial-speed-c1-f64-s17.json"
            trial.write_text(json.dumps({"params": {"agents": 500, "events": 24}}))
            with patch("sys.argv", args + ["--agents", "500"]), redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit):
                    main()
                host.write_text(json.dumps({"elf": str(elf), "memory_mib": 256}))
                with self.assertRaises(SystemExit):
                    main()
            host.write_text(json.dumps(dict(elf=str(elf), memory_mib=256, agents=500,
                                            events=24, vcpu_affinity="auto")))
            with patch("sys.argv", args + ["--agents", "500"]):
                main()
            for different in [["--agents", "1000"], ["--agents", "500", "--vcpu-affinity", "off"]]:
                with self.subTest(different=different), patch("sys.argv", args + different), redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit) as exc:
                        main()
                    self.assertEqual(exc.exception.code, 2)


if __name__ == "__main__":
    unittest.main()
