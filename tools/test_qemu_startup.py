"""Exercise the launcher's QMP startup against a private Unix-socket peer."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from qmp import Monitor

LAUNCHER = Path(__file__).resolve().with_name("qemu-placement.py")
spec = importlib.util.spec_from_file_location("placement", LAUNCHER)
placement = importlib.util.module_from_spec(spec)
spec.loader.exec_module(placement)


def emulate(mode, delay, path):
    if mode == "no-monitor":
        signal.pause()
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(path))
        listener.listen()
        path.with_suffix(".listening").touch()
        sock, _ = listener.accept()
    with sock, sock.makefile("rwb") as stream:
        stream.write(b'{"QMP":{}}\n')
        stream.flush()
        replies = (("qmp_capabilities", {}), ("query-cpus-fast", [{"cpu-index": 0, "thread-id": os.getpid()}]),
                   ("cont", {}))
        for name, value in replies:
            assert json.loads(stream.readline())["execute"] == name
            if name == "cont" and mode == "shutdown":
                return 0
            if name == "qmp_capabilities":
                if mode == "exit":
                    return 42
                if mode == "eof":
                    sock.shutdown(socket.SHUT_RDWR)
                    signal.pause()
                if mode == "hold":
                    # The launcher has to interrupt its own read and reap us.
                    signal.signal(signal.SIGTERM, lambda sig, _: path.with_suffix(".signal").write_text(str(sig)))
                    path.with_suffix(".waiting").touch()
                    while True:
                        signal.pause()
            reply = json.dumps({"return": value}).encode() + b"\n"
            if name == "qmp_capabilities" and mode == "delay":
                stream.write(reply[:3])
                stream.flush()
                time.sleep(delay)
                reply = reply[3:]
            stream.write(reply)
            stream.flush()
    return 33


class QemuLookupTests(unittest.TestCase):
    def test_remote_launches_select_the_toolchain_wrapper(self):
        wrapper = LAUNCHER.with_name("remote-bin") / "qemu-system-x86_64"
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / wrapper.name
            binary.symlink_to(sys.executable)
            modes = (
                ({}, binary),
                ({"AGENT_OS_REMOTE_WORKER": "1"}, wrapper),
                ({"AGENT_OS_VM_RESERVED": "1"}, wrapper),
            )
            for flags, expected in modes:
                env = {"PATH": directory, **flags}
                with self.subTest(flags=flags), patch.dict(os.environ, env, clear=True):
                    path = placement.launch_environment()["PATH"]
                    self.assertEqual(shutil.which(binary.name, path=path), str(expected))


class CoreLeaseTests(unittest.TestCase):
    def group(self, cpu, _field):
        return f"test-{os.getpid()}-{cpu // 2}"

    def test_fixed_siblings_share_one_lease(self):
        with patch.object(placement, "cpu_file", self.group):
            cpus, leases = placement.lease_cores(3, {}, fixed=[3, 2, 4])
        for lease in leases:
            self.addCleanup(lease.close)
        self.assertEqual(cpus, [3, 2, 4])
        self.assertEqual(len(leases), 2)

    def test_automatic_map_uses_distinct_cores(self):
        with patch.object(placement, "cpu_file", self.group), patch.object(
            placement, "ranked_cores", return_value=[2, 3, 4]
        ):
            cpus, leases = placement.lease_cores(2, {})
        for lease in leases:
            self.addCleanup(lease.close)
        self.assertEqual(cpus, [2, 4])

    def test_cross_process_exclusion_and_release(self):
        with patch.object(placement, "cpu_file", self.group):
            _, leases = placement.lease_cores(2, {}, fixed=[2, 3])
        for lease in leases:
            self.addCleanup(lease.close)
        probe = [
            sys.executable, "-c",
            "import errno, socket, sys\n"
            "with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as sock:\n"
            "    try: sock.bind(chr(0) + sys.argv[1])\n"
            "    except OSError as exc: sys.exit(exc.errno)\n",
            leases[0].getsockname()[1:].decode(),
        ]
        self.assertEqual(subprocess.run(probe).returncode, placement.errno.EADDRINUSE)
        for lease in leases:
            lease.close()
        self.assertEqual(subprocess.run(probe).returncode, 0)


class QmpStartup(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(tmp.cleanup)
        self.directory = Path(tmp.name)
        self.socket = self.directory / "qmp"

    def spawn(self, args):
        self.journal = self.directory / "startup.jsonl"
        self.journal.touch()
        proc = subprocess.Popen(args, start_new_session=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                env=os.environ | {"AGENT_OS_DIAGNOSTICS": str(self.directory),
                                                  "AGENT_OS_BOOT_ID": "ab" * 16,
                                                  "AGENT_OS_BOOT_TRACE": str(self.journal)})

        def cleanup():
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            proc.communicate()
        self.addCleanup(cleanup)
        return proc

    def peer(self, mode, delay=0):
        return [sys.executable, "-B", __file__, "--emulate", mode, str(delay)]

    def launch(self, mode):
        return self.spawn([sys.executable, "-B", LAUNCHER, "--socket", self.socket, "--count", "1",
                           "--affinity", "off", "--prealloc", "off", "--", *self.peer(mode)])

    def wait_for(self, marker, proc):
        limit = time.monotonic() + 10
        while not self.socket.with_suffix(marker).exists():
            self.assertIsNone(proc.poll(), "peer exited before " + marker)
            self.assertLess(time.monotonic(), limit, marker)
            time.sleep(.01)

    def exit_record(self):
        record, = self.directory.glob("qemu-*.json")
        return json.loads(record.read_bytes())

    def events(self, *, failed=True):
        rows = [json.loads(line) for line in self.journal.read_bytes().splitlines()]
        self.assertEqual({row["session"] for row in rows}, {"ab" * 16})
        self.assertEqual({row["source"] for row in rows}, {"launcher"})
        times = [int(row["ns"]) for row in rows]
        self.assertEqual(times, sorted(times))
        self.assertEqual(rows[-1]["event"], "emulator-exit")
        if not failed:
            self.assertFalse(any(row["event"] == "failure" for row in rows))
            return rows
        fault, = [row for row in rows if row["event"] == "failure"]
        self.assertLess(rows.index(fault), next(i for i,row in enumerate(rows) if row["event"] == "cleanup"))
        self.assertEqual(fault["kind"], self.exit_record()["first_failure"]["kind"])
        return rows

    def stages(self, mode):
        sidecar = self.directory / "stages"
        sidecar.touch()
        with patch.dict(os.environ, {"AGENT_OS_BOOT_STAGES": str(sidecar)}):
            proc = self.launch(mode)
        proc.communicate(timeout=20)
        raw = sidecar.read_bytes()
        self.assertNotIn(str(self.directory).encode(), raw)
        self.assertNotIn(b"no-monitor", raw)
        rows = list(map(json.loads, raw.splitlines()))
        self.assertTrue(all(row["session"] == "ab" * 16 and row["pid"] == proc.pid for row in rows))
        self.assertEqual(rows[0]["event"], "popen")
        summary = rows[-1]
        self.assertEqual(summary["event"], "attempts")
        events = self.events(failed=mode != "normal")
        child, = (e["pid"] for e in events if e["event"] == "emulator-start")
        self.assertTrue(all(row["child"] == child for row in rows[1:]))
        self.assertFalse(Path(f"/proc/{child}").exists())
        return summary, events

    def test_stages_on_unmodified_connection_deadline(self):
        # A local peer that never listens exercises the actual absolute timeout.
        summary, events = self.stages("no-monitor")
        failure, = (r for r in events if r["event"] == "failure")
        deadline, = (r for r in events if r["event"] == "qmp-connect")
        self.assertEqual((failure["phase"], failure["kind"]), ("qmp-connect", "timeout"))
        self.assertEqual(deadline["timeout_s"], 10)
        self.assertGreaterEqual(int(failure["ns"]), int(deadline["deadline_ns"]))
        self.assertLess(int(failure["ns"]), int(next(r["ns"] for r in events if r["event"] == "cleanup")))
        self.assertFalse({"qmp-cont", "submit-begin", "submit-sent"} & {e["event"] for e in events})
        self.assertIsNone(summary["connected_ns"])
        self.assertEqual(set(summary["counts"]), {"2"})
        self.assertTrue(0 < summary["samples"] <= 41)
        self.assertEqual(self.exit_record()["first_failure"]["kind"], "timeout")
        print("isolated-timeout", json.dumps(summary))

    def test_stages_on_normal_start(self):
        summary, events = self.stages("normal")
        self.assertEqual(summary["counts"]["0"], 1)
        self.assertEqual(summary["connected_ns"], summary["last_ns"])
        self.assertIn("qmp-cont", [e["event"] for e in events])
        self.assertNotIn("failure", [e["event"] for e in events])

    def test_listener_has_a_connection_deadline(self):
        proc = self.spawn([sys.executable, "-c", "import signal; signal.pause()"])
        with patch.object(placement, "QMP_CONNECT_TIMEOUT", .05):
            with self.assertRaisesRegex(TimeoutError, "connection deadline"):
                placement.connect(proc, str(self.socket))

    def test_slow_fragmented_capabilities_reply(self):
        proc = self.spawn([*self.peer("delay", .2), "-qmp", f"unix:{self.socket},server=on,wait=off"])
        self.wait_for(".listening", proc)
        with patch.object(placement, "QMP_CONNECT_TIMEOUT", .05):
            with Monitor(placement.connect(proc, str(self.socket))) as monitor:
                self.assertIsNone(monitor.sock.gettimeout())
                self.assertEqual(monitor.vcpu_threads(), [proc.pid])
                monitor.call("cont")
        self.assertEqual(proc.wait(timeout=5), 33)

    def test_emulator_exits_during_handshake(self):
        proc = self.launch("exit")
        _, err = proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 42, err)
        self.assertEqual(self.exit_record()["exit_code"], 42)
        self.assertNotIn("qmp-cont", [row["event"] for row in self.events()])
        self.assertEqual(self.exit_record()["first_failure"]["phase"], "qmp-handshake")

    def test_guest_exits_as_it_resumes(self):
        proc = self.launch("shutdown")
        _, err = proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 0, err)
        self.assertEqual(self.exit_record()["exit_code"], 0)
        self.assertEqual(self.exit_record()["first_failure"]["phase"], "qmp-cont")
        self.assertIn("qmp-negotiated", [row["event"] for row in self.events()])

    def test_eof_with_live_emulator(self):
        proc = self.launch("eof")
        _, err = proc.communicate(timeout=10)
        self.assertEqual(proc.returncode, 1, err)
        self.assertIn(b"QMP socket closed", err)
        self.assertIsNone(self.exit_record()["launcher_signal"])
        self.assertEqual(self.exit_record()["first_failure"]["kind"], "eof")
        self.assertEqual([e["signal"] for e in self.events() if e["event"] == "cleanup-send"], [signal.SIGTERM])

    def test_cancel_while_waiting_for_reply(self):
        proc = self.launch("hold")
        self.wait_for(".waiting", proc)
        proc.terminate()
        _, err = proc.communicate(timeout=5)
        self.assertEqual(proc.returncode, 128 + signal.SIGTERM, err)
        self.assertEqual(int(self.socket.with_suffix(".signal").read_text()), signal.SIGTERM)
        record = self.exit_record()
        self.assertEqual(record["launcher_signal"], signal.SIGTERM)
        self.assertEqual(record["signal"], signal.SIGKILL)
        rows = self.events()
        self.assertEqual(record["first_failure"], dict(phase="qmp-handshake", kind="signal", signal=15, origin="unknown"))
        self.assertEqual([e["signal"] for e in rows if e["event"] == "signal-received"], [signal.SIGTERM])
        self.assertEqual([e["signal"] for e in rows if e["event"] == "cleanup-send"], [signal.SIGTERM, signal.SIGKILL])

    def test_private_failure_does_not_include_message_or_change_during_cleanup(self):
        with patch.dict(os.environ, {"AGENT_OS_DIAGNOSTICS": str(self.directory)}):
            record = placement.ExitRecord("qemu")
            record.exception("qmp-connect", TimeoutError("private endpoint"))
            record.fail("cleanup", "signal")
            record.finish(-15, None)
        entry = self.exit_record()
        self.assertNotIn("private", json.dumps(entry))
        self.assertEqual(entry["first_failure"], dict(phase="qmp-connect", kind="timeout", errno=None))


if __name__ == "__main__":
    if sys.argv[1:2] == ["--emulate"]:
        address = sys.argv[sys.argv.index("-qmp") + 1]
        path = Path(address.removeprefix("unix:").partition(",server=")[0])
        sys.exit(emulate(sys.argv[2], float(sys.argv[3]), path))
    unittest.main()
