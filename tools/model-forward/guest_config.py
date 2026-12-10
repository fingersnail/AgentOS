"""Publish a run's HTTPS endpoint and bearer in one private guest configuration."""
import contextlib
import datetime
import os
from pathlib import Path
import ssl
import sys
import tempfile

from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import ec

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from tls_fixture import NAME, certificate, write_config
from tls_relay import proxy


def tls_identity(directory):
    now = datetime.datetime.now(datetime.timezone.utc)
    day = datetime.timedelta(days=1)
    issuer = "Agent OS model forwarding root"
    ca = ec.generate_private_key(ec.SECP256R1())
    key = ec.generate_private_key(ec.SECP256R1())
    root = certificate(issuer, issuer, ca, ca, now - day, now + day, ca=True)
    leaf = certificate(NAME, issuer, key, ca, now - day, now + day)
    pem = serialization.Encoding.PEM
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    context.num_tickets = 0
    context.set_alpn_protocols(["http/1.1"])
    # OpenSSL loads its chain by filename. Drop the file before accepting clients.
    with tempfile.NamedTemporaryFile(dir=directory) as chain:
        chain.write(leaf.public_bytes(pem))
        chain.write(key.private_bytes(pem, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
        chain.flush()
        context.load_cert_chain(chain.name)
    return context, root.public_bytes(pem).decode("ascii")


@contextlib.contextmanager
def guest_endpoint(server, path):
    parent = path.parent.resolve(strict=True)
    markers = (directory / ".git" for directory in (parent, *parent.parents))
    if any(marker.is_file() or (marker / "HEAD").is_file() for marker in markers):
        raise ValueError("guest configuration must be outside the repository")
    if not server.guest_key:
        raise ValueError("guest configuration requires a bounded authenticated run")
    path = parent / path.name
    with tempfile.TemporaryDirectory(dir=parent) as tmp:
        directory = Path(tmp)
        context, ca = tls_identity(directory)
        with proxy(context, server.server_port) as port:
            staged = directory / "guest.conf"
            write_config(staged, dict(MODEL_NAME=server.model, MODEL_API_KEY=server.guest_key,
                                      MODEL_BASE_URL=f"https://10.0.2.2:{port}/v1", TLS_CA_PEM=ca))
            # Publish complete contents without replacing an existing file or symlink.
            identity = staged.stat()
            os.link(staged, path)
            try:
                yield port
            finally:
                # The private staging link keeps the inode from being recycled.
                with contextlib.suppress(FileNotFoundError):
                    if os.path.samestat(identity, path.lstat()):
                        path.unlink()
