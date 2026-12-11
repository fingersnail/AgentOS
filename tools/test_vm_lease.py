"""Check VM reservation ordering and inheritance with private lock files."""
import fcntl
import multiprocessing
import os
import shutil
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import time
import unittest
from unittest.mock import patch

import vm_lease


def reserve_in_child(slot, vm, contended, acquired, release):
    flock = fcntl.flock

    def observe(handle, operation):
        if os.path.samestat(os.fstat(handle.fileno()), vm.stat()) and operation & fcntl.LOCK_EX:
            # Probe the real lock even for a blocking request, so the parent
            # knows the VM actually refused this child before it tests the slot.
            try:
                return flock(handle, operation | fcntl.LOCK_NB)
            except BlockingIOError:
                contended.set()
                if operation & fcntl.LOCK_NB:
                    raise
        return flock(handle, operation)

    with patch.object(fcntl, "flock", observe), vm_lease.reservation([slot, vm]):
        acquired.set()
        release.wait()


class VmLeaseTest(unittest.TestCase):
    def test_wait_for_vm_without_keeping_slot(self):
        ctx = multiprocessing.get_context("spawn")
        contended, acquired, release = (ctx.Event() for _ in range(3))
        with TemporaryDirectory() as tmp:
            vm, slot = Path(tmp) / "vm.lock", Path(tmp) / "slot.lock"
            with vm.open("a") as holder, slot.open("a") as available:
                fcntl.flock(holder, fcntl.LOCK_EX)
                child = ctx.Process(target=reserve_in_child, args=(slot, vm, contended, acquired, release))
                child.start()
                try:
                    self.assertTrue(contended.wait(5), "child did not encounter the occupied VM")
                    deadline = time.monotonic() + 5
                    while True:
                        try:
                            fcntl.flock(available, fcntl.LOCK_EX | fcntl.LOCK_NB)
                            break
                        except BlockingIOError:
                            if time.monotonic() >= deadline:
                                self.fail("waiting for the VM kept another client from using the slot")
                            time.sleep(.01)
                    self.assertFalse(acquired.is_set())
                    fcntl.flock(available, fcntl.LOCK_UN)
                    fcntl.flock(holder, fcntl.LOCK_UN)
                    self.assertTrue(acquired.wait(5), "child did not acquire the released resources")
                    for handle in (available, holder):
                        with self.assertRaises(BlockingIOError):
                            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                finally:
                    release.set()
                    child.join(5)
                    if child.is_alive():
                        child.kill()
                        child.join()
                self.assertEqual(child.exitcode, 0)

    def test_launcher_preserves_workload_arguments_and_directory(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            tools = root / "tools"
            tools.mkdir()
            caller = root / "inputs"
            caller.mkdir()
            (root / "scripts").mkdir()
            (root / "scripts/env.sh").touch()
            launcher = tools / "run-qemu.sh"
            shutil.copy2(Path(__file__).with_name(launcher.name), launcher)
            reserve = tools / "remote-vm-run.sh"
            reserve.write_text('#!/bin/sh\nprintf "%s\\0" "$PWD" "$AGENT_OS_KERNEL" "$@"\n')
            reserve.chmod(0o755)
            (caller / "workload data").write_bytes(b"input")
            args = ["--scenario", "run-program", "--no-forward", "--kernel", "installed.elf",
                    "--smp", "2", "--file", "program=workload data", "--timeout", "20"]
            env = dict(os.environ, AGENT_OS_REMOTE_WORKER="1", AGENT_OS_VM_RESERVED="0")
            captured = subprocess.check_output([launcher, *args], cwd=caller, env=env)
            expected = [str(caller), str(caller / "installed.elf"), str(launcher), *args]
            self.assertEqual(captured.decode().split("\0"), [*expected, ""])

    def test_nested_command_reuses_actual_owner(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "vm").mkdir()
            path = root / "vm/vm.lock"
            path.touch()
            env = dict(os.environ, AGENT_OS_TOOLCHAIN_DIR=tmp, AGENT_OS_VM_RESERVED="1")
            script = str(Path(vm_lease.__file__).resolve())
            cmd = [sys.executable, script]
            code = ("import pathlib,sys; from vm_lease import inherited; "
                    "assert inherited(pathlib.Path(sys.argv[1]))")
            result = subprocess.run([*cmd, *cmd, sys.executable, "-c", code, str(path)],
                                    cwd=Path(__file__).parent, env=env, timeout=8)
            self.assertEqual(result.returncode, 0)


if __name__ == "__main__":
    unittest.main()
