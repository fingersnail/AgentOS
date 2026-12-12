import fcntl
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from threading import Event, local
import unittest
from unittest.mock import patch

from q1 import grade_pool


class GradePoolTests(unittest.TestCase):
    def test_free_worker_takes_next_submission_and_keeps_result_order(self):
        third_started = Event()

        def check(lane):
            if lane == 0:
                self.assertTrue(third_started.wait(3), "a free checker never received lane 2")
            elif lane == 2:
                third_started.set()
            return lane

        with (
            TemporaryDirectory() as tmp,
            patch.object(grade_pool, "gettempdir", return_value=tmp),
            patch.object(grade_pool, "cores", return_value=[0, 1]),
            patch.object(os, "sched_setaffinity"),
            patch.dict(os.environ, AGENT_OS_CHECKERS="2"),
        ):
            self.assertEqual(grade_pool.checked_map(check, range(3)), [0, 1, 2])

    def test_parallel_checker_reserves_two_cpus_and_leaves_the_third_free(self):
        affinity = local()
        pair_started = Event()
        single_started = Event()
        names = ["parallelize-compute-squares", "log-summary"]

        with TemporaryDirectory() as tmp:
            def check(name):
                cpus = affinity.cpus
                for cpu in cpus:
                    path = Path(tmp) / f"agent-os-original-checkers-{os.getuid()}" / str(cpu)
                    with path.open("a") as contender, self.assertRaises(BlockingIOError):
                        fcntl.flock(contender, fcntl.LOCK_EX | fcntl.LOCK_NB)
                if name == names[0]:
                    pair_started.set()
                    self.assertTrue(single_started.wait(3))
                else:
                    single_started.set()
                    self.assertTrue(pair_started.wait(3))
                return cpus

            with (
                patch.object(grade_pool, "gettempdir", return_value=tmp),
                patch.object(grade_pool, "cores", return_value=[3, 4, 5]),
                patch.object(os, "cpu_count", return_value=3),
                patch.object(os, "sched_setaffinity", side_effect=lambda pid, cpus: setattr(affinity, "cpus", tuple(cpus))),
                patch.dict(os.environ, AGENT_OS_CHECKERS="2"),
            ):
                self.assertEqual(grade_pool.checked_map(check, names, task_name=str), [(3, 4), (5,)])

    def test_two_visible_cpus_with_only_one_available_cannot_grade_speed(self):
        with (
            TemporaryDirectory() as tmp,
            patch.object(grade_pool, "gettempdir", return_value=tmp),
            patch.object(grade_pool, "cores", return_value=[0]),
            patch.object(os, "cpu_count", return_value=2),
            patch.dict(os.environ, AGENT_OS_CHECKERS="1"),
        ):
            with self.assertRaisesRegex(ValueError, "requires 2 checker CPUs"):
                grade_pool.checked_map(self.fail, ["parallelize-compute-squares"], task_name=str)
