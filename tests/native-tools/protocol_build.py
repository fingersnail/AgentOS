"""Build identical test drivers against two immutable git objects."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess as sp
import tomllib

from cases import require
from isolation import ROOT

BASE = "1d31c51ac837eb68834f3b88cd84c1caaa56a507"
PACKAGES = ("core", "data", "language", "build")
HERE = Path(__file__).resolve().parent


def revision(name):
    return sp.check_output(["git", "rev-parse", "--verify", "--end-of-options", name+"^{commit}"],
                           cwd=ROOT, text=True).strip()


def locked(path):
    return {(p["name"], p["version"], p.get("source"), p.get("checksum"))
            for p in tomllib.loads(path.read_text())["package"] if p.get("source")}


def build(root, rev, packages):
    root.mkdir()
    src = root / "checkout"
    src.mkdir()
    root = root/"driver"
    root.mkdir()
    with sp.Popen(["git", "archive", rev], cwd=ROOT, stdout=sp.PIPE) as archive:
        sp.run(["tar", "-x", "-C", src], stdin=archive.stdout, check=True)
        require(archive.wait() == 0, "git archive")
    deps = ['serde_json = {version="1",default-features=false,features=["alloc"]}',
            'base64 = {version="0.22",default-features=false,features=["alloc"]}']
    for name in [*PACKAGES, *(["protocol"] if packages else [])]:
        path = json.dumps(str(src/"tools/native"/name))
        key = name if name == "protocol" else name+"_tools"
        deps.append(f'{key} = {{package="wagent-native-{name}",path={path}}}')
    features = [f'raw-{p} = ["native"]' for p in PACKAGES]
    (root/"Cargo.toml").write_text('\n'.join([
        '[workspace]', '[package]', 'name="protocol-probe"', 'version="0.0.0"', 'edition="2024"',
        '[[bin]]', 'name="protocol-probe"', 'path="bridge.rs"', '[features]', 'profile=[]',
        'native=[]', *features, '[dependencies]', *deps, '']))
    for f in ("bridge.rs", "meter.rs"):
        shutil.copyfile(HERE/f, root/f)
    shutil.copyfile(src/"Cargo.lock", root/"Cargo.lock")
    env = dict(os.environ, CARGO_TARGET_DIR=str(root/"target"), RUSTFLAGS="-C instrument-coverage",
               LLVM_PROFILE_FILE=str(root/"build-%p.profraw"))
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    with (root/"build.log").open("wb") as log:
        sp.run(["cargo", "metadata", "--offline", "--format-version", "1"], cwd=root,
               env=env, stderr=log, stdout=sp.DEVNULL, check=True)
        require(locked(root/"Cargo.lock") <= locked(src/"Cargo.lock"), "unpinned registry dependency")
        sp.run(["cargo", "build", "--offline", "--locked", "-j", "6", "--features",
                ",".join(["profile", *("raw-"+p for p in packages)])],
               cwd=root, env=env, stdout=log, stderr=log, check=True)
    return root/"target/debug/protocol-probe"


def profiler():
    sysroot = sp.check_output(["rustc", "--print", "sysroot"], text=True).strip()
    host = re.search(r"^host: (\S+)", sp.check_output(["rustc", "-vV"], text=True), re.M)[1]
    return Path(sysroot)/"lib/rustlib"/host/"bin/llvm-profdata"


def counts(report):
    # Rust v0 mangling keeps identifier byte lengths, as does legacy mangling.
    # Count function entries, not blocks, source lines or guessed byte ratios.
    result = {}
    for label, crate in (("json", "serde_json"), ("base64", "base64")):
        rows = re.findall(r"^  (\S*" + str(len(crate)) + crate + r"\S*):\n"
                          r"(?:    (?!Function count:)[^\n]*\n)*    Function count: (\d+)$",
                          report, re.M)
        if not rows:
            raise RuntimeError("missing instrumented "+crate)
        methods = ({"to_vec": "3ser6to_vec", "from_slice": "2de10from_slice"} if label == "json"
                   else {"encode": "6Engine6encode", "decode": "6Engine6decode"})
        for method, symbol in methods.items():
            result[method] = sum(int(n) for fn, n in rows if symbol in fn and "5inner" not in fn)
        result[label] = sum(int(n) for _, n in rows)
    return result


def interval(directory, tool):
    with (directory/"profile.txt").open("wb") as log:
        sp.run([tool, "show", "--all-functions", "--counts", directory/"interval.profraw"],
               stdout=log, check=True)
    return counts((directory/"profile.txt").read_text())
