"""Generated public v1 probes. Only the request crosses the VM boundary."""
from base64 import b64decode, b64encode
from dataclasses import dataclass
from gzip import compress
import json
from pathlib import PurePosixPath
from random import Random


def require(test, reason):
    if not test:
        raise ValueError(reason)


def encode(data):
    return b64encode(data).decode("ascii")


def decode(data):
    require(type(data) is str, "base64 string required")
    raw = b64decode(data, validate=True)
    require(encode(raw) == data, "noncanonical base64")
    return raw


def file(data, mode=0o644):
    return dict(mode=mode, data_b64=encode(data))


def request(*argv, stdin=b"", files=None, dirs=None, env=None):
    return dict(v=1, argv=list(argv), cwd="/work", env=env or {}, stdin_b64=encode(stdin),
                files=files or {}, dirs={"/work": 0o755, **(dirs or {})})


def unique(pairs):
    require(len(dict(pairs)) == len(pairs), "duplicate JSON key")
    return dict(pairs)


def path(value):
    require(type(value) is str and value.startswith("/work/") and "\0" not in value
            and ".." not in value.split("/") and str(PurePosixPath(value)) == value,
            "noncanonical or out-of-workspace delta")


def mode(value):
    require(type(value) is int and 0 <= value <= 0o7777, "invalid mode")


def parse(data):
    r = json.loads(data.decode("utf-8"), object_pairs_hook=unique)
    require(type(r) is dict and set(r) == {"v", "status", "stdout_b64", "stderr_b64",
                                           "writes", "mkdirs", "removes"}, "v1 response keys")
    require(type(r["v"]) is int and r["v"] == 1 and type(r["status"]) is int, "v1 version/status")
    decode(r["stdout_b64"])
    decode(r["stderr_b64"])
    require(type(r["writes"]) is dict and type(r["mkdirs"]) is dict and type(r["removes"]) is list,
            "v1 delta containers")
    changed = [*r["writes"], *r["mkdirs"], *r["removes"]]
    for p in changed:
        path(p)
    require(len(changed) == len(set(changed)), "duplicate or conflicting delta")
    for f in r["writes"].values():
        require(type(f) is dict and set(f) == {"mode", "data_b64"}, "v1 file")
        mode(f["mode"])
        decode(f["data_b64"])
    for m in r["mkdirs"].values():
        mode(m)
    return r


@dataclass
class Step:
    req: dict
    status: int | None = 0  # None means an explicit failure, never a missing response.
    out: bytes = b""
    err: bytes | None = b""  # None means a nonempty diagnostic.
    writes: dict | None = None
    mkdirs: dict | None = None
    removes: tuple = ()

    def check(self, raw):
        response = parse(raw)
        status = response["status"]
        require(status not in (0, 127) if self.status is None else status == self.status,
                f"status expected {self.status if self.status is not None else 'nonzero'}, got {status}")
        for stream, expected in (("stdout", self.out), ("stderr", self.err)):
            actual = decode(response[stream + "_b64"])
            require(actual == expected if expected is not None else bool(actual),
                    f"{stream} expected {repr(expected)[:96] if expected is not None else 'diagnostic'}, "
                    f"got {actual[:96]!r} ({len(actual)} bytes)")
        for name, expected in (("writes", self.writes or {}), ("mkdirs", self.mkdirs or {}),
                               ("removes", sorted(self.removes))):
            actual = sorted(response[name]) if name == "removes" else response[name]
            require(actual == expected, f"{name} expected {str(expected)[:140]}, got {str(actual)[:140]}")
        return response


@dataclass
class Artifact(Step):
    """An artifact's exact representation is private to the native compiler."""
    output: str = ""
    allowed: tuple = ()
    executable: bool = False

    def check(self, raw):
        r = parse(raw)
        require(r["status"] == 0 and not decode(r["stderr_b64"]) and not decode(r["stdout_b64"]),
                "compiler failed or wrote unexpected diagnostics")
        require(not r["mkdirs"] and not r["removes"] and self.output in r["writes"]
                and set(r["writes"]) <= {self.output, *self.allowed}, "missing or unexpected build artifact")
        artifact = r["writes"][self.output]
        binary = decode(artifact["data_b64"])
        require(binary and not binary.startswith(b"\x7fELF"), "empty or ELF artifact")
        if self.executable:
            require(artifact["mode"] & 0o100, "missing executable mode")
        return r


def failed(req, code=None):
    return Step(req, code, err=None)


def cases(seed):
    rng = Random(seed)
    token = rng.getrandbits(96).to_bytes(12, "big").hex()
    text = token.encode()
    binary = b"\0\xff\r\n" + rng.randbytes(127)
    for size in (0, 1, 2, 3, 4095, 4096, 4097, 65537):
        data = rng.randbytes(size)
        yield f"stdin-{size}", [Step(request("cat", stdin=data), out=data)]
    yield "relative", [Step(request("cat", "./space \u03bb", files={"/work/space \u03bb": file(binary)}), out=binary)]
    yield "sparse", [Step(request("cat", "a/b", files={"/work/a/b": file(text)}), out=text)]
    yield "cwd-env", [Step(request("bash", "-c", 'cd sub && printf "%s" "$TAG" && pwd',
                                   dirs={"/work/sub": 0o755}, env={"TAG": token}), out=text+b"/work/sub\n")]
    yield "pipeline", [Step(request("bash", "-c", "cat | cat | cat", stdin=binary), out=binary)]
    yield "exit", [Step(request("bash", "-c", "exit 23"), 23)]
    yield "stderr", [Step(request("bash", "-c", "printf '%s' " + token + " >&2"), err=text)]
    yield "unknown", [failed(request("unknown-" + token), 127)]
    yield "missing", [failed(request("cat", token), 1)]
    yield "no-read", [failed(request("cat", "hidden", files={"/work/hidden": file(text, 0)}))]
    yield "no-traverse", [failed(request("cat", "private/x", files={"/work/private/x": file(text)},
                                        dirs={"/work/private": 0o600}))]
    yield "no-write", [failed(request("bash", "-c", "echo x > locked", files={"/work/locked": file(text, 0o444)}))]
    yield "no-exec", [failed(request("./program", files={"/work/program": file(b"#!/bin/sh\ntrue\n")}))]
    yield "no-elf", [failed(request("./program", files={"/work/program": file(b"\x7fELF" + binary, 0o755)}))]
    yield "no-volume", [failed(request("cat", "/m7/volume/bin/sh"))]
    yield "no-host", [failed(request("cat", "/proc/self/cmdline"))]
    yield "no-linux", [failed(request("linux.run", "/bin/true"), 127)]
    yield "workspace", [
        Step(request("mkdir", "out"), mkdirs={"/work/out": 0o755}),
        Step(request("bash", "-c", "cat > out/x", stdin=binary), writes={"/work/out/x": file(binary)}),
        Step(request("chmod", "600", "out/x"), writes={"/work/out/x": file(binary, 0o600)}),
        Step(request("cat", "out/x"), out=binary),
        Step(request("rm", "out/x"), removes=("/work/out/x",)),
        failed(request("cat", "out/x"), 1),
    ]
    for index, (key, value) in enumerate((("v", 2), ("argv", []), ("cwd", "relative"), ("stdin_b64", "YQ"),
                       ("files", {"x": file(text)}), ("files", {"/../x": file(text)}),
                       ("files", {"/work/x": file(text, 0o10000)}), ("dirs", {"relative": 0o755}),
                       ("files", {"/work": file(text)}), ("files", {"/work/x": file(text),
                                                                     "/work/x/y": file(binary)}))):
        yield f"invalid-{index}-{key}", [failed({**request("true"), key: value})]
    yield "arg-limit", [failed(request("echo", *(["a"] * 1025)))]
    yield "text-search", [Step(request("grep", "-E", "^" + token + "$", stdin=b"x\n"+text+b"\n"), out=text+b"\n")]
    yield "numeric", [Step(request("sort", "-n", stdin=b"100\n-1\n3\n"), out=b"-1\n3\n100\n")]
    yield "jq", [Step(request("jq", "-r", ".key", stdin=json.dumps({"key": token}).encode()), out=text+b"\n")]
    yield "sqlite", [Step(request("sqlite3", ":memory:", "select length('" + token + "');"), out=b"24\n")]
    yield "python", [Step(request("python3", "-B", "-c", "import sys; print(sys.argv[1][::-1])", token),
                           out=text[::-1]+b"\n")]
    yield "recipe", [Step(request("make", files={"/work/Makefile": file(b"all:\n\t@echo "+text+b"\n")}), out=text+b"\n")]
    yield "nested-shell", [Step(request("bash", "-c", 'sh -c \'printf "%s" "$KEY"\' | cat',
                                        env={"KEY": token}), out=text)]
    yield "script-mode", [Step(request("./local", token,
                                      files={"/work/local": file(b'#!/bin/bash\nprintf "%s" "$1"\n', 0o755)}),
                                  out=text)]
    yield "nonzero-delta", [Step(request("bash", "-c", "printf ok > saved && exit 6"), 6,
                                 writes={"/work/saved": file(b"ok")})]
    yield "copy-rename", [
        Step(request("cp", "a", "b", files={"/work/a": file(binary)}), writes={"/work/b": file(binary)}),
        Step(request("mv", "b", "c"), writes={"/work/c": file(binary)}, removes=("/work/b",)),
        Step(request("cat", "a", "c"), out=binary*2)]
    yield "find", [Step(request("find", ".", "-maxdepth", "1", "-type", "f", "-name", "*.xyz", "-print",
                                files={"/work/"+token+".xyz": file(text), "/work/skip": file(b"")}),
                        out=b"./"+text+b".xyz\n")]
    yield "count", [Step(request("wc", "-c", stdin=binary), out=b"131\n")]
    yield "filter", [Step(request("bash", "-c", "head -c 3 | tr a-z A-Z | tail -1", stdin=b"abcde"), out=b"ABC")]
    yield "gzip", [Step(request("gzip", "-d", stdin=compress(binary, mtime=0)), out=binary)]
    yield "sed-edit", [Step(request("sed", "-i", "s/before/"+token+"/", "label",
                                    files={"/work/label": file(b"before\n", 0o640)}),
                            writes={"/work/label": file(text+b"\n", 0o640)})]
    yield "grep-no-match", [Step(request("grep", "-n", "absent", stdin=text), 1)]
    yield "ripgrep", [Step(request("rg", "-n", token, "-", stdin=b"\n"+text+b"\n"), out=b"2:"+text+b"\n")]
    yield "diff-status", [Step(request("diff", "one", "two",
                                      files={"/work/one": file(b"a\n"), "/work/two": file(text+b"\n")}),
                              1, b"1c1\n< a\n---\n> "+text+b"\n")]
    yield "vim-edit", [Step(request("vim", "-Nu", "NONE", "-i", "NONE", "-n", "-es", "-S", "change.vim", "sample",
                                    files={"/work/change.vim": file(b"%s/key/"+text+b"/g\nwq\n"),
                                           "/work/sample": file(b"key key\n")}, env={"HOME": "/work"}),
                            writes={"/work/sample": file(text+b" "+text+b"\n")})]
    factor = rng.randint(2, 99)
    source = f"program p\ninteger n\nread(*,*) n\nprint '(I0)', n*{factor}\nend program p\n"
    yield "compile-run", [
        Artifact(request("gfortran", "-O2", "-fopenmp", "-o", "prog", "src.f90",
                         files={"/work/src.f90": file(source.encode())}), output="/work/prog", executable=True),
        *(Step(request("./prog", stdin=f"{n}\n".encode()), out=f"{n*factor}\n".encode())
          for n in (rng.randint(10, 99), -7))]
    yield "compile-error", [failed(request("gfortran", "-O2", "-fopenmp", "-c", "bad.f90",
                                           files={"/work/bad.f90": file(b"program bad\n???\nend\n")}), 1)]
    yield "proof", [Artifact(request("coqc", "ProofCase.v", files={
        "/work/ProofCase.v": file(f"Goal {factor} + 1 = {factor+1}.\nProof. reflexivity. Qed.\n".encode())}),
        output="/work/ProofCase.vo", allowed=("/work/ProofCase.glob", "/work/.ProofCase.aux",
                                              "/work/ProofCase.vos", "/work/ProofCase.vok"))]
    yield "proof-error", [failed(request("coqc", "bad.v",
                                        files={"/work/bad.v": file(b"Goal False.\nProof. exact I. Qed.\n")}))]
    yield "python-child", [Step(request("python", "-c",
                               "import subprocess,sys; subprocess.run(['printf','%s',sys.argv[1]],check=True)",
                               token), out=text)]
    yield "sqlite-state", [Step(request("sqlite3", ":memory:",
                                        "create table x(a); insert into x values (7),(12); select sum(a) from x;"),
                                out=b"19\n")]


def exercise(steps, invoke):
    files, dirs = {}, {}
    for index, step in enumerate(steps):
        req = dict(step.req, files={**files, **step.req["files"]}, dirs={**dirs, **step.req["dirs"]})
        try:
            raw = invoke(json.dumps(req, separators=(",", ":"), ensure_ascii=False).encode())
            r = step.check(raw)
        except (ValueError, TimeoutError) as error:
            raise ValueError(f"step {index}, {step.req['argv'][:1]}: {error}") from error
        files.update(r["writes"])
        dirs.update(r["mkdirs"])
        for item in r["removes"]:
            files.pop(item, None)
            dirs.pop(item, None)
