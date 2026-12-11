#!/usr/bin/env python3
"""Exercise the kernel TLS client against a fresh loopback CA or public roots."""
import argparse
from pathlib import Path
import secrets
import socket
import sys
import tempfile

sys.dont_write_bytecode = True
from tls_fixture import fixture, local_settings
from tls_guest import boot


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", choices=["local", "public", "all"], default="local")
    parser.add_argument("--kernel", type=Path)
    parser.add_argument("--accel", choices=["auto", "kvm", "tcg"], default="auto")
    args = parser.parse_args()
    if args.case in ("local", "all"):
        with tempfile.TemporaryDirectory() as directory, fixture(Path(directory)) as endpoints:
            sentinel = secrets.token_urlsafe(24 + secrets.randbelow(16))
            boot(args, "tls-client", local_settings(endpoints, sentinel),
                 [f"tls-client: config present=true bytes={len(sentinel)}",
                  "tls-client: local status=200 body=ok",
                  "tls-client: reject hostname=HostnameMismatch",
                  "tls-client: reject expired=InvalidCertificate"], sentinel)
    if args.case in ("public", "all"):
        ip = socket.getaddrinfo("example.com", 443, socket.AF_INET, socket.SOCK_STREAM)[0][4][0]
        boot(args, "tls-client", {"TLS_PUBLIC_IPV4": ip},
             ["tls-client: config present=false bytes=0",
              "tls-client: public host=example.com roots=webpki status=200"])


if __name__ == "__main__":
    main()
