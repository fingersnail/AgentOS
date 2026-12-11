"""Verify byte-transparent keep-alive and delivery before upstream completion."""
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import socket
import ssl
import tempfile
import threading
import unittest

from tls_fixture import NAME, fixture
from tls_relay import proxy


def exact(sock, length):
    data = bytearray()
    while len(data) < length:
        chunk = sock.recv(length - len(data))
        if not chunk:
            raise EOFError("incomplete test message")
        data.extend(chunk)
    return data


class StreamingProxy(unittest.TestCase):
    def test_first_chunk_and_reused_connection(self):
        post = b"POST /v1/test HTTP/1.1\r\nHost: agent-os.test\r\nX-Probe: a=b\r\nContent-Length: 3\r\n\r\nabc"
        head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Probe: unchanged\r\n\r\n3\r\none\r\n"
        tail = b"3\r\ntwo\r\n0\r\n\r\n"
        second = b"GET /next HTTP/1.1\r\nHost: agent-os.test\r\nConnection: close\r\n\r\n"
        reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
        first_consumed = threading.Event()

        def upstream(listener):
            conn, _ = listener.accept()
            with conn:
                conn.settimeout(5)
                self.assertEqual(exact(conn, len(post)), post)
                conn.sendall(head)
                self.assertTrue(first_consumed.wait(5), "first chunk buffered by proxy")
                conn.sendall(tail)
                self.assertEqual(exact(conn, len(second)), second)
                conn.sendall(reply)

        with tempfile.TemporaryDirectory() as tmp, fixture(Path(tmp)) as endpoints, socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            listener.settimeout(5)
            context = ssl.create_default_context(cadata=endpoints.root_pem)
            with proxy(endpoints.server_context, listener.getsockname()[1]) as port, ThreadPoolExecutor(1) as pool:
                worker = pool.submit(upstream, listener)
                with socket.create_connection(("127.0.0.1", port), timeout=5) as raw:
                    with context.wrap_socket(raw, server_hostname=NAME, suppress_ragged_eofs=False) as client:
                        client.sendall(post)
                        self.assertEqual(exact(client, len(head)), head)
                        first_consumed.set()
                        self.assertEqual(exact(client, len(tail)), tail)
                        client.sendall(second)
                        self.assertEqual(exact(client, len(reply)), reply)
                        self.assertEqual(client.recv(1), b"")
                        client.unwrap().close()
                worker.result()


if __name__ == "__main__":
    unittest.main()
