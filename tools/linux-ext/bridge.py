"""Bridge stdio to a session socket or to the host's loopback timing proxy."""
import os
import socket
import sys
import threading


def main():
    tcp = sys.argv[1:2] == ["--loopback"]
    with socket.socket(socket.AF_INET if tcp else socket.AF_UNIX) as peer:
        if tcp:
            peer.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        peer.connect(("127.0.0.1", int(sys.argv[2])) if tcp else sys.argv[1])

        def send():
            try:
                while data := os.read(0, 65536):
                    peer.sendall(data)
                peer.shutdown(socket.SHUT_WR)
            except OSError:
                return

        threading.Thread(target=send, daemon=True).start()
        while data := peer.recv(65536):
            view = memoryview(data)
            while view:
                view = view[os.write(1, view):]


if __name__ == "__main__":
    main()
