"""Loopback TLS 1.3 fixture shared by host stream tests and the QEMU driver."""
import contextlib
import datetime as dt
import hashlib
import ipaddress
import os
from pathlib import Path
import socket
import socketserver
import ssl
import sys
import tempfile
import threading
from dataclasses import dataclass

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID

NAME = "agent-os.test"
BODY = b"agent-os https ok\n"


def identity(name):
    return x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, name)])


def certificate(subject, issuer, key, signing_key, start, end, *, ca=False):
    builder = (x509.CertificateBuilder().subject_name(identity(subject))
               .issuer_name(identity(issuer)).public_key(key.public_key())
               .serial_number(x509.random_serial_number()).not_valid_before(start)
               .not_valid_after(end).add_extension(x509.BasicConstraints(ca, 0 if ca else None), True)
               .add_extension(x509.KeyUsage(True, False, False, False, False,
                                            ca, ca, None, None), True))
    if not ca:
        names = [x509.DNSName(subject)]
        if subject == NAME:
            names.append(x509.IPAddress(ipaddress.IPv4Address("10.0.2.2")))
        builder = builder.add_extension(x509.SubjectAlternativeName(names), False)
        builder = builder.add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH]), False)
    return builder.sign(signing_key, hashes.SHA256())


class Server(socketserver.ThreadingTCPServer):
    daemon_threads = True

    def __init__(self, ctx):
        self.ctx = ctx
        super().__init__(("127.0.0.1", 0), Handler)


class Handler(socketserver.BaseRequestHandler):
    def handle(self):
        self.request.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self.request.settimeout(8)
        try:
            with self.server.ctx.wrap_socket(self.request, server_side=True) as conn:
                with conn.makefile("rb") as stream:
                    method, path, _ = stream.readline(1024).split()
                    headers = {}
                    for _ in range(32):
                        line = stream.readline(1024)
                        if line == b"\r\n":
                            break
                        name, value = line.split(b":", 1)
                        headers[name.lower()] = value.strip()
                    else:
                        return
                    if method == b"GET" and path in (b"/probe", b"/truncated"):
                        body = BODY
                    elif method == b"POST" and path == b"/echo":
                        length = int(headers[b"content-length"])
                        if not 0 <= length <= 32768:
                            return
                        body = stream.read(length)
                        if len(body) != length:
                            return
                    else:
                        return
                conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\nConnection: close\r\n\r\n" % len(body) + body)
                if path == b"/truncated":
                    os.close(conn.detach())
                else:
                    conn.unwrap().close()
        except (OSError, ValueError, KeyError):
            # Rejected handshakes and early client disconnects complete here.
            pass


@dataclass
class Endpoints:
    valid: int
    wrong: int
    expired: int
    root_pem: str
    server_context: ssl.SSLContext


def local_settings(endpoints, sentinel):
    return {"TLS_TEST_PORT": endpoints.valid, "TLS_WRONG_PORT": endpoints.wrong,
            "TLS_EXPIRED_PORT": endpoints.expired, "TLS_CA_PEM": endpoints.root_pem,
            "MODEL_API_KEY": sentinel, "TLS_TEST_KEY_SHA256": hashlib.sha256(sentinel.encode()).hexdigest()}


def write_config(path, settings):
    """Create a private configuration. Multiline values use a literal block."""
    with os.fdopen(os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w", encoding="utf-8") as out:
        for name, value in settings.items():
            value = str(value)
            if "\n" in value:
                out.write(f"{name}<<END_CERT\n{value.rstrip()}\nEND_CERT\n")
            else:
                out.write(f"{name}={value}\n")


@contextlib.contextmanager
def fixture(directory):
    now = dt.datetime.now(dt.timezone.utc)
    day = dt.timedelta(days=1)
    ca = ec.generate_private_key(ec.SECP256R1())
    issuer = "Agent OS fixture root"
    root = certificate(issuer, issuer, ca, ca, now - 30 * day, now + 30 * day, ca=True)
    root_pem = root.public_bytes(serialization.Encoding.PEM).decode("ascii")
    with contextlib.ExitStack() as stack:
        ports = []
        for subject, expired in ((NAME, False), ("other.test", False), (NAME, True)):
            key = ec.generate_private_key(ec.SECP256R1())
            cert = certificate(subject, issuer, key, ca, now - 3 * day, now + (-1 if expired else 3) * day)
            # The parent temporary directory is private. OpenSSL needs a filename.
            pem = directory / "server.pem"
            with pem.open("xb") as handle:
                handle.write(cert.public_bytes(serialization.Encoding.PEM))
                handle.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                                               serialization.NoEncryption()))
            ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            ctx.minimum_version = ssl.TLSVersion.TLSv1_3
            ctx.num_tickets = 0
            ctx.set_alpn_protocols(["http/1.1"])
            ctx.load_cert_chain(pem)
            pem.unlink()
            if subject == NAME and not expired:
                server_context = ctx
            server = stack.enter_context(Server(ctx))
            thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
            thread.start()
            stack.callback(thread.join)
            stack.callback(server.shutdown)
            ports.append(server.server_address[1])
        yield Endpoints(*ports, root_pem, server_context)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp, fixture(Path(tmp)) as endpoints:
        # A public CA and ephemeral listener ports are handed to the parent test.
        der_b64 = "".join(endpoints.root_pem.splitlines()[1:-1])
        print(endpoints.valid, endpoints.expired, der_b64, flush=True)
        sys.stdin.buffer.read(1)
