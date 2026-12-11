from pathlib import Path
import tempfile
import unittest

from bench_turns import recording_lines
from turn_tail import Samples


class TurnAttribution(unittest.TestCase):
    def test_disk_markers_preserve_serial_order_across_carriers(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            first, second = b"agent.turn earlier\n", b"agent.turn later\n"
            with (root / "turns.raw").open("wb") as disk:
                disk.write(b"agent-turn-trace-v1\n")
                disk.seek(512)
                disk.write(first)
                disk.seek(1024)
                disk.write(second)
            serial = root / "serial.log"
            serial.write_text(f"agent.trace-block 1024 {len(second)}\n"
                              f"wake\nagent.trace-block 512 {len(first)}\n")
            self.assertEqual(list(recording_lines(serial)), ["agent.turn later", "wake\n", "agent.turn earlier"])

    def test_schedstat_interpolation(self):
        samples = Samples()
        samples.at.extend((100, 200))
        samples.run.extend((20, 60))
        samples.wait.extend((30, 50))
        self.assertEqual(samples.point(150), (40, 40))
        self.assertIsNone(samples.point(99))
