"""Forward a session's loopback model connection and time requests at the CLI end."""

import json
import os
import selectors
import socket
import socketserver
import subprocess
import sys
import threading
import time


def waiting_time(spans, start, end, rendezvous=None):
    """Union of intervals in the measured window, excluding time held at the start barrier."""
    cursor, total = start, 0
    for begin, finish in sorted(spans):
        begin, finish = max(begin, cursor), min(finish, end)
        if finish > begin:
            total += finish - begin
            if rendezvous:
                total -= max(0, min(finish, rendezvous[1]) - max(begin, rendezvous[0]))
            cursor = finish
    return total


class Forward(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        begin = finish = None
        method = b""

        def record():
            if method == b"POST " and begin is not None and finish is not None:
                os.write(self.server.intervals, (json.dumps([begin, finish]) + "\n").encode())

        try:
            with socket.socket(socket.AF_UNIX) as peer, selectors.DefaultSelector() as ready:
                peer.connect(self.server.upstream)
                ready.register(self.request, selectors.EVENT_READ, peer)
                ready.register(peer, selectors.EVENT_READ, self.request)
                while ready.get_map():
                    for event, _ in ready.select():
                        data = event.fileobj.recv(65536)
                        if not data:
                            if event.fileobj is peer:
                                return
                            peer.shutdown(socket.SHUT_WR)
                            ready.unregister(self.request)
                            continue
                        if event.fileobj is self.request:
                            # On a reused HTTP/1.1 connection a new request follows
                            # the previous response. Exclude time spent executing tools.
                            if finish is not None:
                                record()
                                begin = finish = None
                                method = b""
                            if begin is None:
                                begin = time.monotonic_ns()
                            method += data[: 5 - len(method)]
                        event.data.sendall(data)
                        if event.fileobj is peer:
                            finish = time.monotonic_ns()
        except (BrokenPipeError, ConnectionResetError):
            pass
        finally:
            record()


def main(port, command):
    # Only this CLI's offline namespace can use the TCP socket. Its sole upstream
    # is the Unix socket mounted into this namespace by the workload fixture.
    with open("/measure/model-waits.jsonl", "ab", buffering=0) as intervals:
        with socketserver.ThreadingTCPServer(("127.0.0.1", port), Forward) as server:
            server.intervals = intervals.fileno()
            server.upstream = f"/relay/{port}"
            thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
            thread.start()
            try:
                return subprocess.call(command)
            finally:
                server.shutdown()
                thread.join()


if __name__ == "__main__":
    sys.exit(main(int(sys.argv[1]), sys.argv[2:]))
