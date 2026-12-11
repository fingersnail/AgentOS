"""Expose exactly two loopback services inside the Linux baseline's private network namespace."""
import argparse
from contextlib import ExitStack, contextmanager
import os
from pathlib import Path
import resource
import selectors
import socket
import socketserver
import subprocess
import sys
from threading import Thread


def disable_nagle(sock):
    # This driver also runs standalone inside the CLI's network namespace.
    if sock.family in (socket.AF_INET, socket.AF_INET6):
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)


@contextmanager
def collector_file_limits():
    """Allow one collector to hold the pipes and sockets of all its lanes."""
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft == hard:
        yield soft
        return
    resource.setrlimit(resource.RLIMIT_NOFILE, (hard, hard))
    try:
        yield soft
    finally:
        resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))


class Unix(socketserver.ThreadingMixIn, socketserver.UnixStreamServer):
    daemon_threads = True


@contextmanager
def relay(source, target, *, backlog=None):
    class Handler(socketserver.BaseRequestHandler):
        def handle(self):
            disable_nagle(self.request)
            family = socket.AF_UNIX if isinstance(target, str) else socket.AF_INET
            with socket.socket(family) as peer, selectors.DefaultSelector() as ready:
                disable_nagle(peer)
                peer.connect(target)
                ready.register(peer, selectors.EVENT_READ, self.request)
                ready.register(self.request, selectors.EVENT_READ, peer)
                while ready.get_map():
                    for event, _ in ready.select():
                        try:
                            data = event.fileobj.recv(65536)
                            if data:
                                event.data.sendall(data)
                            else:
                                event.data.shutdown(socket.SHUT_WR)
                                ready.unregister(event.fileobj)
                        except OSError:
                            return
    cls = Unix if isinstance(source, str) else socketserver.ThreadingTCPServer
    with cls(source, Handler, bind_and_activate=False) as server:
        if backlog is not None:
            server.request_queue_size = backlog
        server.server_bind()
        server.server_activate()
        thread = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
        thread.start()
        try:
            yield server.server_address
        finally:
            server.shutdown()
            thread.join()


@contextmanager
def outside(folder, ports, *, backlog=None):
    with ExitStack() as stack:
        for port in ports:
            stack.enter_context(relay(str(Path(folder)/str(port)), ("127.0.0.1", port), backlog=backlog))
        yield


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backlog", type=int)
    limits = parser.add_mutually_exclusive_group()
    limits.add_argument("--nofile", type=int, help="soft file descriptor limit for the isolated lane")
    limits.add_argument("--trace-lanes", action="store_true", help="multiplex trace lanes with their original file limits")
    parser.add_argument("ports")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.nofile is not None:
        _, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
        resource.setrlimit(resource.RLIMIT_NOFILE, (args.nofile, hard))
    with ExitStack() as stack:
        env = None
        if args.trace_lanes:
            lane_limit = stack.enter_context(collector_file_limits())
            env = os.environ.copy()
            env.setdefault("Q1_LANE_NOFILE", str(lane_limit))
        for port in map(int, args.ports.split(",")):
            stack.enter_context(relay(("127.0.0.1", port), f"/relay/{port}", backlog=args.backlog))
        sys.exit(subprocess.call(args.command, env=env))
