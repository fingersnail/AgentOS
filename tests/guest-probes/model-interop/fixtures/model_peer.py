"""Host the repository's fixed model behind a TLS relay for the Rust client."""
from contextlib import ExitStack
import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[4]
sys.path[:0] = [str(ROOT / "tests"), str(ROOT / "tools")]
from benchmarks.model import service
from tls_fixture import fixture
from tls_relay import proxy

with TemporaryDirectory() as directory, ExitStack() as stack:
    wd = Path(directory)
    (wd / "script.json").write_text(json.dumps({
        "seed": 7, "steps": 4, "first_token_ms": 4, "token_interval_ms": 2,
    }))
    server = (ROOT / "tests/benchmarks/model-provider.mjs" if sys.argv[1] == "q3"
              else Path(__file__).with_name("prefix-provider.mjs"))
    upstream = stack.enter_context(service(["node", str(server), directory], r"port=(\d+)"))
    certs = stack.enter_context(fixture(wd))
    port = stack.enter_context(proxy(certs.server_context, int(upstream[1])))
    print(json.dumps({"directory": directory, "port": port, "ca": certs.root_pem}), flush=True)
    sys.stdin.read()
