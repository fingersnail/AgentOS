"""Supervise one foreground experimental Portal on an explicitly selected Linux VM."""
from contextlib import contextmanager
import json
from pathlib import Path, PurePosixPath
import re
import shlex
import subprocess
import time
from uuid import UUID, uuid4

from benchmarks.core import Pending
from .linux_modes import interpreter_evidence, launch_evidence, launcher, switches


class Deployment:
    def __init__(self, config):
        spec = json.loads(config.read_bytes())
        alias = spec["ssh"]
        if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]*",alias):
            raise ValueError("expected a configured SSH alias for the experimental VM")
        self.ssh = ["ssh","-T","-o","BatchMode=yes","-o","ConnectTimeout=5","--",alias]
        self.boot = str(UUID(spec["boot_id"]))
        self.ext = PurePosixPath(spec["extension_dir"])
        self.out = PurePosixPath(spec["output_root"])/("q1-"+uuid4().hex)
        self.command = spec["command"]
        if not self.ext.is_absolute() or not self.out.is_absolute() or not isinstance(self.command,list) or not self.command:
            raise ValueError("supply absolute VM directories and the foreground Portal argv")
        if not all(isinstance(s,str) and s and "\0" not in s for s in self.command):
            raise ValueError("invalid experimental Portal argv")

    def argv(self, command):
        return [*self.ssh,"exec "+shlex.join(command)]

    def output(self, command):
        return subprocess.check_output(self.argv(command),stderr=subprocess.DEVNULL,timeout=12)

    def control(self, verb):
        return self.output(["python3",str(self.ext/"launch.py"),verb,"--out",str(self.out)])

    def record(self):
        return json.loads(self.control("status"))


@contextmanager
def running(config, mode, directory, timeout):
    vm = Deployment(config)
    actual = vm.output(["cat","/proc/sys/kernel/random/boot_id"]).decode().strip()
    if actual!=vm.boot or actual==Path("/proc/sys/kernel/random/boot_id").read_text().strip():
        raise Pending("SSH target does not match the configured independent Linux VM boot")
    if switches(mode)["scheduler"]=="on":
        status = json.loads(vm.output(["python3",str(vm.ext/"scheduler.py"),"status"]))
        if not status.get("observing"):
            raise Pending("selected VM has no active m7_wait observer")
    evidence = {}
    command = launcher(vm.ext,vm.out,mode,vm.command)
    proc = subprocess.Popen(vm.argv(command),stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    try:
        until = time.monotonic()+min(timeout,60)
        while proc.poll() is None:
            try:
                record = vm.record()
            except subprocess.CalledProcessError:
                record = {}
            if record.get("active") and all(record.get(k)==v for k,v in switches(mode).items()):
                break
            if time.monotonic()>=until:
                raise TimeoutError("experimental Linux launcher failed to become active")
            time.sleep(.2)
        if proc.poll() is not None:
            raise RuntimeError(f"experimental Linux launcher exited {proc.returncode} during startup")
        yield evidence
    finally:
        try:
            if proc.poll() is None:
                try:
                    vm.control("stop")
                except subprocess.SubprocessError:
                    # A lost SSH reply can precede a successful idempotent stop.
                    if not vm.record().get("finished"):
                        vm.control("stop")
            proc.wait(timeout=15)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
        record = vm.record()
        evidence.update(launch_evidence(record,mode),vm_launch_dir=str(vm.out))
        if record["interpreter"]=="on":
            path = directory/"vm-interpreter.jsonl"
            path.write_bytes(vm.output(["cat",str(vm.out/"interpreter.jsonl")]))
            counts = interpreter_evidence([(None,path,0)],directory/"interpreter-steps.json")
            if evidence["interpreter_steps"]!=counts["interpreter_steps"]:
                raise ValueError("VM interpreter count differs from launch.py status")
            evidence.update(counts)
