"""Observe current x86-64 Linux blocking syscalls of SCHED_EXT process trees via procfs."""

from collections import defaultdict
import os
from pathlib import Path
import socket
import struct

EXT = 7
READ = {0, 19, 45, 47, 299}  # read, readv, recvfrom, recvmsg, recvmmsg
WRITE = {1, 20, 44, 46, 307}
PROC = Path("/proc")


def read(path):
    try:
        return path.read_text()
    except (OSError, UnicodeError):
        return ""


def children(path):
    try:
        return list(path.iterdir())
    except OSError:
        return []


def link(path):
    try:
        return os.readlink(path)
    except OSError:
        return ""


def unix_peers():
    """UNIX_DIAG_PEER exposes connected sockets by inode without reading their contents."""
    peers = {}
    try:
        with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 4) as sock:
            sock.settimeout(0.04)
            req = struct.pack("=BBHIIIII", socket.AF_UNIX, 0, 0, 0xFFFFFFFF, 0, 4, 0, 0)
            sock.send(struct.pack("=IHHII", 16 + len(req), 20, 0x301, 1, 0) + req)
            while True:
                msg = sock.recv(262144)
                pos = 0
                while pos + 16 <= len(msg):
                    size, typ = struct.unpack_from("=IH", msg, pos)
                    if typ in (2, 3) or size < 32:
                        return peers
                    (inode,) = struct.unpack_from("=I", msg, pos + 20)
                    attr = pos + 32
                    while attr + 4 <= pos + size:
                        length, kind = struct.unpack_from("=HH", msg, attr)
                        if length < 4:
                            break
                        if kind == 2 and length >= 8:
                            (peers[inode],) = struct.unpack_from("=I", msg, attr + 4)
                        attr += (length + 3) & ~3
                    pos += (size + 3) & ~3
    except OSError:
        return peers


def tcp_peers(namespaces):
    peers = {}
    for directory in namespaces.values():
        endpoints = {}
        for table in ["tcp", "tcp6"]:
            for line in read(directory / "net" / table).splitlines()[1:]:
                row = line.split()
                if len(row) > 9 and row[3] == "01":
                    endpoints[row[1], row[2]] = int(row[9])
        for (local, remote), inode in endpoints.items():
            other = endpoints.get((remote, local))
            if other:
                peers[inode] = other
    return peers


def io_owners(cpus, pending):
    # Resolve only descriptors involved in an observed blocking operation.
    # A CPU-only tree or a set of futex sleepers needs no fd or socket census.
    fds = {}
    for pid, nr, fd, _ in pending:
        if nr in READ or nr in WRITE:
            name = link(PROC / str(pid) / "fd" / str(fd))
            if name.startswith(("pipe:[", "socket:[")):
                fds[pid, fd] = name
    pipes = {name for name in fds.values() if name.startswith("pipe:")}
    sockets = {int(name[8:-1]) for name in fds.values() if name.startswith("socket:")}
    peers = unix_peers() if sockets else {}
    if sockets - peers.keys():
        namespaces = {}
        for (pid, _), name in fds.items():
            if name.startswith("socket:") and int(name[8:-1]) not in peers:
                directory = PROC / str(pid)
                namespaces[link(directory / "ns/net")] = directory
        peers.update(tcp_peers(namespaces))
    other_end = {f"socket:[{inode}]": f"socket:[{peers[inode]}]" for inode in sockets if inode in peers}
    matching = pipes | set(other_end.values())
    pipe_owners, socket_owners = defaultdict(set), defaultdict(set)
    if not matching:
        return fds, pipe_owners, socket_owners, other_end
    for pid in cpus:
        directory = PROC / str(pid)
        for entry in children(directory / "fd"):
            target = link(entry)
            if target not in matching:
                continue
            if target.startswith("socket"):
                socket_owners[target].add(pid)
            else:
                for line in read(directory / "fdinfo" / entry.name).splitlines():
                    if line.startswith("flags:"):
                        access = int(line.split()[1], 8) & os.O_ACCMODE
                        if access != os.O_RDONLY:
                            pipe_owners[target, "write"].add(pid)
                        if access != os.O_WRONLY:
                            pipe_owners[target, "read"].add(pid)
                        break
    return fds, pipe_owners, socket_owners, other_end


def sample(groups=None):
    cpus = {}
    parents, pending = defaultdict(set), []
    sleeping = 0
    pids = groups if groups is not None else (int(d.name) for d in children(PROC) if d.name.isdecimal())
    for pid in pids:
        directory = PROC / str(pid)
        stat = read(directory / "stat").rpartition(") ")[2].split()
        if len(stat) < 39 or (groups is None and int(stat[38]) != EXT):
            continue
        cpus[pid] = int(stat[36])
        parents[int(stat[1])].add(pid)
        tasks = children(directory / "task") if groups is None else (PROC / str(t) for t in groups[pid])
        for task in tasks:
            fields = stat if task.name == directory.name else read(task / "stat").rpartition(") ")[2].split()
            if len(fields) < 39 or fields[0] not in ("D", "S") or int(fields[38]) != EXT:
                continue
            sleeping += 1
            call = read(task / "syscall").split()
            if len(call) < 3 or not call[0].isdigit():
                continue
            nr = int(call[0])
            if nr not in READ and nr not in WRITE and nr not in (61, 247):
                continue
            pending.append((pid, nr, int(call[1], 0), int(call[2], 0)))
    fds, pipe_owners, socket_owners, other_end = io_owners(cpus, pending)
    edges = {}
    for waiter, nr, arg0, arg1 in pending:
        providers = ()
        if nr in (61, 247):  # wait4 or waitid(P_PID). wait-any is attributable only with one child.
            target = arg0 if nr == 61 else arg1 if arg0 == 1 else 0
            actual = parents.get(waiter, set())
            if target in actual:
                providers = [target]
            elif (nr == 61 and target & 0xFFFFFFFF == 0xFFFFFFFF or nr == 247 and arg0 == 0) and len(
                actual
            ) == 1:
                providers = actual
            kind = 1
        elif nr in READ | WRITE and (name := fds.get((waiter, arg0))):
            if name.startswith("pipe:"):
                providers = pipe_owners[name, "write" if nr in READ else "read"]
                kind = 2
            else:
                providers = socket_owners.get(other_end.get(name), ())
                kind = 3
        else:
            continue
        providers = set(providers) - {waiter}
        # A shared pipe with several writers doesn't identify which one will supply this read.
        if len(providers) == 1:
            edges[waiter, providers.pop()] = kind
    hints = {}
    for waiter, provider in edges:
        n, _ = hints.get(provider, (0, -1))
        hints[provider] = (n + 1, cpus[waiter])
        hints.setdefault(waiter, (0, cpus[provider]))
    return edges, hints, len(cpus), sleeping
