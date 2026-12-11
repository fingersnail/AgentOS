#!/usr/bin/env python3
"""Live blocking workloads; the scheduler observes only the Linux tasks and their file descriptors."""

import argparse
import json
import multiprocessing as mp
import os
from pathlib import Path
import resource
import socket
from summary import distribution
import time

from scheduler import snapshot


def tree_migrations(pid):
    """Sample while all workers, including the second hop, are still alive."""
    here = Path(f"/proc/{pid}")
    sched = (here / "sched").read_text().splitlines()
    own = next((int(line.split(":")[1]) for line in sched if line.split(":")[0].strip() == "se.nr_migrations"), None)
    if own is None:
        return None
    children = (here / f"task/{pid}/children").read_text().split()
    return own + sum(tree_migrations(int(child)) for child in children)


def accounting():
    usage = [resource.getrusage(who) for who in (resource.RUSAGE_SELF, resource.RUSAGE_CHILDREN)]
    state = snapshot()
    return dict(tree_cpu_ns=round(sum(u.ru_utime + u.ru_stime for u in usage) * 1e9),
                voluntary_switches=sum(u.ru_nvcsw for u in usage),
                involuntary_switches=sum(u.ru_nivcsw for u in usage),
                observer_cpu_ns=state.get("observer_cpu_ns", 0),
                **{"scx_" + k: v for k, v in state.get("counters", {}).items()})


def compute(us):
    until = time.thread_time_ns() + us * 1000
    while time.thread_time_ns() < until:
        pass


class WorkPhases:
    """Worker clocks share the guest monotonic clock; one leaf writes each slot."""
    def __init__(self, rounds, workers):
        self.rounds = rounds
        self.workers = workers
        self.begin = mp.RawArray("q", workers * rounds)
        self.end = mp.RawArray("q", workers * rounds)
        self.sent = []

    def segments(self, times):
        result = []
        for i, elapsed in enumerate(times):
            # Fan-in completes after the last provider finishes its computation.
            slot = max(range(i, self.workers * self.rounds, self.rounds), key=self.end.__getitem__)
            start = self.sent[i]
            begin, end = self.begin[slot], self.end[slot]
            if not start <= begin <= end <= start + elapsed:
                raise ValueError("worker timestamps outside request window")
            result.append([begin - start, end - begin, start + elapsed - end])
        return result


def work(us, phases, slot):
    if phases is None:
        compute(us)
        return
    phases.begin[slot] = time.monotonic_ns()
    compute(us)
    phases.end[slot] = time.monotonic_ns()


def chain_worker(channel, depth, work_us, phases, slot):
    if depth:
        inner, outer = socket.socketpair()
        child = os.fork()
        if child == 0:
            channel.close()
            inner.close()
            chain_worker(outer, depth - 1, work_us, phases, slot)
            os._exit(0)
        outer.close()
    while token := channel.recv(1):
        if depth:
            inner.sendall(token)
            token = inner.recv(1)
        else:
            work(work_us, phases, slot)
            slot += 1
        channel.sendall(token)
    if depth:
        inner.close()
        os.waitpid(child, 0)
    channel.close()


def socket_load(fan, depth, rounds, phases):
    clients, pids = [], []
    for worker in range(fan):
        a, b = socket.socketpair()
        pid = os.fork()
        if not pid:
            a.close()
            for sock in clients:
                sock.close()
            chain_worker(b, depth, 1800, phases, worker * rounds)
            os._exit(0)
        b.close()
        clients.append(a)
        pids.append(pid)
    times, misses = [], 0
    for i in range(rounds):
        token = bytes([i % 251 + 1])
        start = time.monotonic_ns()
        for sock in clients:
            sock.sendall(token)
        for sock in clients:
            while True:
                reply = sock.recv(1)
                if not reply:
                    raise ValueError("socket closed without this round's reply")
                if reply == token:
                    break
                misses += 1
        times.append(time.monotonic_ns() - start)
        if phases is not None:
            phases.sent.append(start)
    migrations = tree_migrations(os.getpid())
    for sock in clients:
        sock.close()
    for pid in pids:
        if os.waitpid(pid, 0)[1]:
            raise ValueError("worker failed")
    return times, misses, migrations


def condition_worker(i, cond, turn, reply, phases, workers):
    misses = 0
    slot = i
    while True:
        with cond:
            while turn.value not in (i, -1):
                cond.wait()
                if turn.value not in (i, -1):
                    misses += 1
            if turn.value == -1:
                reply.send(misses)
                return
            turn.value = -2
        work(1200, phases, slot)
        slot += workers
        reply.send(i)


def oversubscribed(rounds, phases):
    ctx = mp.get_context("fork")
    workers = 8
    cond, turn = ctx.Condition(), ctx.RawValue("i", -2)
    parent, children = [], []
    for i in range(workers):
        rx, tx = ctx.Pipe(False)
        child = ctx.Process(target=condition_worker, args=(i, cond, turn, tx, phases, workers))
        child.start()
        tx.close()
        parent.append(rx)
        children.append(child)
    times = []
    for i in range(rounds):
        owner = i % workers
        start = time.monotonic_ns()
        with cond:
            turn.value = owner
            cond.notify_all()
        if parent[owner].recv() != owner:
            raise ValueError("wrong condition owner")
        times.append(time.monotonic_ns() - start)
        if phases is not None:
            phases.sent.append(start)
    with cond:
        migrations = tree_migrations(os.getpid())
        turn.value = -1
        cond.notify_all()
    misses = sum(rx.recv() for rx in parent)
    for child in children:
        child.join()
        if child.exitcode:
            raise ValueError("condition worker failed")
    return times, misses, migrations


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--rounds", type=int, default=100)
    parser.add_argument("--phases", action="store_true", help="measure provider entry, completion and reply")
    args = parser.parse_args()
    rows = []
    for case in ["chain", "fan", "oversubscribed"]:
        phases = WorkPhases(args.rounds, 8 if case == "fan" else 1) if args.phases else None
        before = accounting()
        initial_migrations = tree_migrations(os.getpid())
        burners = []
        if case == "oversubscribed":
            for _ in range(max(4, len(os.sched_getaffinity(0)))):
                pid = os.fork()
                if not pid:
                    while True:
                        compute(50000)
                burners.append(pid)
        try:
            times, misses, migrations = (
                socket_load(1, 1, args.rounds, phases)
                if case == "chain"
                else socket_load(8, 0, args.rounds, phases)
                if case == "fan"
                else oversubscribed(args.rounds, phases)
            )
        finally:
            for pid in burners:
                os.kill(pid, 15)
                os.waitpid(pid, 0)
        percentiles = distribution(times)
        row = dict(
            workload=case,
            burners=len(burners),
            migrations=migrations - initial_migrations if migrations is not None else None,
            accounting={k: v - before[k] for k, v in accounting().items() if k in before},
            policy=os.sched_getscheduler(0),
            rounds=len(times),
            useless_wakes=misses,
            p50_ns=percentiles["p50"],
            p99_ns=percentiles["p99"],
            samples_ns=times,
        )
        if phases is not None:
            row["phases_ns"] = phases.segments(times)
        rows.append(row)
        args.out.write_text(json.dumps(rows) + "\n")
        print(case, row["p50_ns"], row["p99_ns"], misses, flush=True)


if __name__ == "__main__":
    main()
