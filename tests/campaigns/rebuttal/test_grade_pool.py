import os
from tempfile import TemporaryDirectory
from threading import Event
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
