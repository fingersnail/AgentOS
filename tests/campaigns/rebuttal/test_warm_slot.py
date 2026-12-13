"""Exercise a real preloaded interpreter across consecutive terminal leases."""
import contextlib
import json
from pathlib import Path
import shutil
import socket
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


@unittest.skipUnless(shutil.which("bwrap"), "requires Linux bubblewrap")
class WarmSlotTest(unittest.TestCase):
    def execute(self, slot, code):
        with tempfile.TemporaryDirectory() as tmp, socket.socket(socket.AF_UNIX) as listener:
            endpoint = str(Path(tmp) / "listener")
            listener.bind(endpoint)
            listener.listen(1)
            request = dict(jsonrpc="2.0", id=1, method="tools/call",
                           params=dict(name="python", arguments=dict(code=code)))
            with slot.lease(listener, "off"), socket.socket(socket.AF_UNIX) as client:
                client.settimeout(10)
                client.connect(endpoint)
                client.sendall(json.dumps(request).encode() + b"\n")
                with client.makefile("rb") as stream:
                    response = json.loads(stream.readline())
            result = json.loads(response["result"]["content"][0]["text"])
            self.assertEqual(result["exit_code"], 0, result["output"])

    def test_private_semaphore_and_declared_roots_across_leases(self):
        ext = Path(__file__).resolve().parents[3] / "tools/linux-ext"
        with patch.object(sys, "path", [str(ext), *sys.path]):
            from terminal_tasks import materialize_bundle
            from warm_slot import WarmSlot

        for roots in [("/workspace",), ("/app", "/workspace", "/data")]:
            with self.subTest(roots=roots), contextlib.closing(WarmSlot(workspace_roots=roots)) as slot:
                slot.clear()
                task = SimpleNamespace(workspace_roots=roots, files={"/workspace/input": b"initial"},
                                       bundle_layout={"files": {"/workspace/input": 0o644},
                                                      "directories": {name: 0o755 for name in roots}})
                paths = materialize_bundle(task, slot.work, slot.data)
                self.execute(slot, """
from pathlib import Path
from multiprocessing import Semaphore
assert Path('/workspace/input').read_bytes() == b'initial'
with Semaphore():
    Path('/workspace/output').write_text('done')
    Path('/dev/shm/lease').touch()
""")
                self.assertEqual((paths["/workspace"] / "output").read_text(), "done")
                self.assertEqual((slot.work / "output").exists(), "/app" not in roots)
                slot.clear()
                self.execute(slot, """
from pathlib import Path
assert not Path('/workspace/output').exists()
assert not Path('/dev/shm/lease').exists()
assert not Path('/workspace/input').exists()
""")
