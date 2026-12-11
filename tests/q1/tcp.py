"""Socket policy for the host measurement facilities (D44)."""
from http import client, server
import socket


def disable_nagle(sock):
    sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)


class ThreadingHTTPServer(server.ThreadingHTTPServer):
    def get_request(self):
        sock, address = super().get_request()
        try:
            disable_nagle(sock)
        except OSError:
            sock.close()
            raise
        return sock, address


class HTTPConnection(client.HTTPConnection):
    def connect(self):
        super().connect()
        disable_nagle(self.sock)


class HTTPSConnection(client.HTTPSConnection):
    def connect(self):
        super().connect()
        disable_nagle(self.sock)
