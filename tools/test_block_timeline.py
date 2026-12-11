import runpy
import tempfile
import unittest
from pathlib import Path

timeline = runpy.run_path(str(Path(__file__).with_name("block-timeline.py")))


class BlockTimelineTests(unittest.TestCase):
    def test_used_record_can_arrive_before_notify(self):
        # Both calls use slot zero. The first notification is appended after
        # its completion, even though its timestamp was sampled before it.
        events = [
            (10, 1, 1, 1), (20, 2, 1, 0), (40, 4, 0, 3),
            (30, 3, 1, 1), (50, 7, 1, 0),
            (60, 1, 2, 0), (70, 2, 2, 0), (80, 3, 1, 0),
            (90, 4, 0, 4), (100, 7, 2, 0),
        ]
        row = timeline["ROW"]
        header = row.pack(int.from_bytes(b"BLKLOG01", "little"), len(events), 0, row.size)
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "guest.bin"
            path.write_bytes(header + b"".join(row.pack(*event) for event in events))
            _, requests = timeline["guest"](path)
        self.assertEqual([(r["caller"], r["notify_ns"], r["used_ns"], r["kick"])
                          for r in requests], [(1, 30, 40, 1), (2, 80, 90, 0)])


if __name__ == "__main__":
    unittest.main()
