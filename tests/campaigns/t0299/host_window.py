"""Host process ticks, guest affinity and per-vCPU run and wait nanoseconds."""
import os
import time
from pathlib import Path

def snapshot(cpus):
    rows={}
    guests={}
    schedules={}
    for pid in Path("/proc").glob("[0-9]*"):
        try:
            st=(pid/"stat").read_text()
            command=st.split("(",1)[1].rsplit(")",1)[0]
            fields=st.rsplit(")",1)[1].split()
            if command.startswith("qemu-system"):
                affinities={thread.name:sorted(os.sched_getaffinity(int(thread.name)))
                            for thread in (pid/"task").iterdir()}
                pinned={tid:mask for tid,mask in affinities.items() if len(mask)==1}
                # QEMU uses its executable name for KVM threads on this host.
                guests[pid.name]=pinned or affinities
                for tid, mask in pinned.items():
                    if mask[0] in cpus:
                        schedules[tid]=[int(pid.name),mask[0],*map(int,(pid/'task'/tid/'schedstat').read_text().split()[:2])]
            cpu=int(fields[36])
            if cpu in cpus:
                rows[pid.name]=[command,int(fields[19]),cpu,int(fields[11])+int(fields[12])]
        except (OSError,ValueError,IndexError):
            continue
    return dict(ns=time.monotonic_ns(),processes=rows,guests=guests,schedstat=schedules)

def wait_free(cpus):
    deadline=time.monotonic()+3600
    while any(set(mask).intersection(cpus) for guest in snapshot(cpus)["guests"].values() for mask in guest.values()):
        if time.monotonic()>=deadline: raise RuntimeError("timing CPUs remain occupied by another guest")
        time.sleep(2)
