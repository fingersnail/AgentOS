"""Recorded tree previews across replay bundle layouts."""
import hashlib
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from q1.recorded_preview import (
    registered_tree_recording,
    tree_preview,
    TREE_FILE,
    TREE_SCRIPT,
    TREE_SNAPSHOT,
)


class RecordedTreePreviewTest(unittest.TestCase):
    def setUp(self):
        self.tree = b"tree/" + b"x" * 47 + b"\n"
        self.tree *= 140
        self.digest = hashlib.sha256(self.tree).hexdigest()
        self.pack = {"snapshot_sha256": "different-layout", "initial": {TREE_FILE: self.digest}}
        self.script = {
            "script_sha256": TREE_SCRIPT,
            "initial": {"snapshot_sha256": TREE_SNAPSHOT},
            "artifacts": {TREE_FILE: {"sha256": self.digest}},
        }

    def test_repacked_tree_recovers_the_recorded_page(self):
        self.assertTrue(registered_tree_recording(self.pack, self.script))
        rendered = self.tree.replace(b"\n", b"$\n")
        clipped = (rendered[:180].decode() + f"…{len(rendered)-360} chars truncated…"
                   + rendered[-180:].decode())
        result = ("Process exited with code 0\nOutput:\nWarning: truncated output (original token count: 1801)\n"
                  "Total output lines: 140\n\n" + clipped)
        operation = {"tool": "exec_command", "arguments": {"cmd": "cat -A /app/tree_map.txt | sed -n '1,230p'"}}
        with TemporaryDirectory() as tmp:
            blobs = Path(tmp)
            (blobs / self.digest).write_bytes(self.tree)
            preview = tree_preview(self.pack, blobs, operation, result)
            self.assertEqual(preview["total_bytes"], len(rendered))
            self.assertEqual(preview["preview_sha256"], hashlib.sha256(rendered[:4096]).hexdigest())
            with self.assertRaisesRegex(ValueError, "visible recording"):
                tree_preview(self.pack, blobs, operation, result.replace("tree/", "other", 1))

    def test_repacked_tree_requires_the_recorded_snapshot_and_file(self):
        self.assertFalse(registered_tree_recording(self.pack, {**self.script, "script_sha256": "other"}))
        self.assertFalse(registered_tree_recording(self.pack, {**self.script, "initial": {}}))
        self.assertFalse(registered_tree_recording(self.pack, {**self.script, "artifacts": {}}))
        self.assertFalse(registered_tree_recording({**self.pack, "initial": {TREE_FILE: "another-tree"}}, self.script))

    def test_original_snapshot_still_selects_the_recording(self):
        self.assertTrue(registered_tree_recording({"snapshot_sha256": TREE_SNAPSHOT}, {"script_sha256": TREE_SCRIPT}))


if __name__ == "__main__":
    unittest.main()
