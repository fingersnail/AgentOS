"""Map guest intervals to vCPU running and runqueue time from host samples."""
from array import array
from bisect import bisect_right
from collections import defaultdict
import csv


class Samples:
    def __init__(self):
        self.at = array("Q")
        self.run = array("Q")
        self.wait = array("Q")

    def point(self, at):
        i = bisect_right(self.at, at) - 1
        if i < 0 or i + 1 == len(self.at):
            return None
        offset, width = at - self.at[i], self.at[i + 1] - self.at[i]
        return tuple(col[i] + (col[i + 1] - col[i]) * offset // width
                     for col in (self.run, self.wait))


class CpuTime:
    def __init__(self, directory):
        self.guest, self.host = [], []
        self.cpus = defaultdict(Samples)
        with (directory / "clock.csv").open() as stream:
            for row in csv.DictReader(stream):
                guest, host = int(row["guest_ns"]), int(row["host_ns"])
                if not self.guest or (self.guest[-1] < guest and self.host[-1] < host):
                    self.guest.append(guest)
                    self.host.append(host)
        with (directory / "vcpu.csv").open() as stream:
            for row in csv.DictReader(stream):
                sample = self.cpus[int(row["cpu"])]
                sample.at.append(int(row["host_ns"]))
                sample.run.append(int(row["run_ns"]))
                sample.wait.append(int(row["runqueue_ns"]))

    def host_time(self, at):
        i = bisect_right(self.guest, at) - 1
        if i < 0 or i >= len(self.guest) - 1:
            return None
        return self.host[i] + (at - self.guest[i]) * (self.host[i+1] - self.host[i]) // (
            self.guest[i+1] - self.guest[i])

    def split(self, cpu, start, end):
        lo, hi = self.host_time(start), self.host_time(end)
        if lo is None or hi is None or cpu not in self.cpus:
            return {"unsampled_ns": end - start}
        a, b = self.cpus[cpu].point(lo), self.cpus[cpu].point(hi)
        if a is None or b is None or hi <= lo:
            return {"unsampled_ns": end - start}
        run, wait = (max(0, y - x) for x, y in zip(a, b))
        # schedstat updates at switches. Interpolated deltas can exceed the
        # interval when a long slice ends. Conserve wall time in that bin.
        scale = max(hi - lo, run + wait)
        run, wait = (n * (end - start) // scale for n in (run, wait))
        return {"vcpu_run_ns": run, "host_runqueue_ns": wait,
                "vcpu_blocked_or_idle_ns": end - start - run - wait}
