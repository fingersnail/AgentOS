"""Opt-in evidence from one untimed boot. Never open a monitor or log paths/argv."""
import json
import os
import time

INTERVAL_NS = 250_000_000


def mark(event, **fields):
    """The scenario opens the exclusive sidecar. Each child appends a single line."""
    try:
        row = dict(session=os.environ["AGENT_OS_BOOT_ID"], event=event,
                   ns=time.monotonic_ns(), pid=os.getpid(), **fields)
        data = (json.dumps(row, separators=(",", ":")) + "\n").encode("ascii")
        fd = os.open(os.environ["AGENT_OS_BOOT_STAGES"], os.O_APPEND | os.O_WRONLY | os.O_NOFOLLOW)
        try:
            os.write(fd, data)
        finally:
            os.close(fd)
    except (KeyError, OSError):
        # A missing record invalidates the evidence. It must not replace the
        # original exception or interrupt termination of a child.
        pass


def _read(pid, field):
    with open(f"/proc/{pid}/{field}", encoding="ascii", errors="replace") as stream:
        return stream.read()


def sample(pid):
    """Return a point observation, never an inferred transition or a wait duration."""
    try:
        fields = _read(pid, "stat").rsplit(")", 1)[1].split()
        run, wait, _ = _read(pid, "schedstat").split()
        chan = _read(pid, "wchan").strip()
        kind = {"folio_wait_bit_common": "folio", "wait_on_page_bit_common": "page",
                "__wait_on_buffer": "buffer", "hrtimer_nanosleep": "sleep", "0": None}.get(chan, "other")
        result = dict(start_ticks=int(fields[19]), major=int(fields[9]), state=fields[0],
                      run_ns=int(run), runqueue_ns=int(wait), wait=kind)
    except (OSError, ValueError, IndexError):
        return None
    return result


class Connection:
    """Summarize the launcher's existing connect attempts. No background polling."""
    def __init__(self):
        self.next_ns = self.cost_ns = self.cpu_ns = self.samples = 0
        self.counts = {}
        self.first = self.last = self.connected = None

    def attempt(self, pid, error):
        now = time.monotonic_ns()
        code = str(error) if error is not None else "unknown"
        self.counts[code] = self.counts.get(code, 0) + 1
        self.first = self.first or now
        self.last = now
        if error == 0:
            self.connected = now
            return
        if now < self.next_ns:
            return
        self.next_ns = now + INTERVAL_NS
        cpu = time.thread_time_ns()
        executable = None
        try:
            # Only compare with the selected toolchain's binary. A wrapper
            # receipt, a process name or an attempted exec cannot establish it.
            path = f"/proc/{pid}/exe"
            if os.path.basename(os.readlink(path)) == "qemu-system-x86_64":
                expected = os.environ["AGENT_OS_TOOLCHAIN_DIR"] + "/vm/bin/qemu-system-x86_64"
                executable = os.path.samestat(os.stat(path), os.stat(expected))
            else:
                executable = False
        except (KeyError, OSError):
            pass
        mark("pending", child=pid, attempt_ns=now, error=error, qemu=executable,
             launcher=sample(os.getpid()), process=sample(pid))
        self.samples += 1
        self.cpu_ns += time.thread_time_ns() - cpu
        self.cost_ns += time.monotonic_ns() - now

    def finish(self, pid):
        mark("attempts", child=pid, first_ns=self.first, last_ns=self.last,
             connected_ns=self.connected, counts=self.counts, samples=self.samples,
             sample_wall_ns=self.cost_ns, sample_cpu_ns=self.cpu_ns)
