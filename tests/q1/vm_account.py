"""Sample the explicitly supplied, already-running experimental QEMU process."""
from contextlib import contextmanager
import os
from pathlib import Path
from threading import Event,Thread
import time


@contextmanager
def sample(pid):
    result = dict(cpu_ns=None,peak_rss_bytes=None)
    if not pid:
        yield result
        return
    root = Path("/proc")/str(pid)
    if not (root/"exe").resolve().name.startswith("qemu-system-"):
        raise ValueError("vm-pid must identify the experimental QEMU process")
    def counters():
        stat = (root/"stat").read_text().rsplit(")",1)[1].split()
        return stat[19],sum(map(int,stat[11:15])),int(stat[21])*os.sysconf("SC_PAGE_SIZE")
    identity,first,peak = counters()
    stop = Event()
    def poll():
        nonlocal peak
        while not stop.wait(.01):
            try:
                ident,_,rss = counters()
            except FileNotFoundError:
                return
            if ident!=identity:
                return
            peak = max(peak,rss)
    thread = Thread(target=poll)
    thread.start()
    try:
        yield result
    finally:
        stop.set()
        thread.join()
        ident,last,rss = counters()
        if ident!=identity:
            raise ValueError("VM identity changed during measurement")
        result.update(cpu_ns=round((last-first)*1e9/os.sysconf("SC_CLK_TCK")),peak_rss_bytes=max(peak,rss))
