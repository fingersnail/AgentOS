"""Run D70 checks with the same AGTOOLS1 image on Linux and wAgent."""
import gzip
import hashlib
import json
from pathlib import PurePosixPath
import struct


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def directory(stream, image):
    header = struct.Struct("<8sQQ32s")
    magic, start, length, expected = header.unpack(stream.read(header.size))
    if magic != b"AGTOOLS1" or length > 32 << 20 or start + length > image.stat().st_size:
        raise ValueError("invalid tool-volume header")
    stream.seek(start)
    raw = stream.read(length)
    if hashlib.sha256(raw).digest() != expected:
        raise ValueError("invalid tool-volume directory hash")
    entries = {}
    for name, offset, size, checksum in json.loads(raw):
        path = PurePosixPath(name)
        if (path.root != "/" or ".." in path.parts or size < 0 or offset < header.size
                or offset + size > start or name in entries):
            raise ValueError(f"invalid tool-volume file: {name}")
        entries[name] = (offset, size, checksum)
    return entries


def linux_tree(image, root, *, include=None):
    """Materialize the immutable T0325 image on the Linux guest's readonly 9p share."""
    with image.open("rb") as stream:
        for name, (offset, size, checksum) in directory(stream, image).items():
            if include is not None and not include(name):
                continue
            target = root / PurePosixPath(name).relative_to("/")
            target.parent.mkdir(parents=True, exist_ok=True)
            stream.seek(offset)
            data = stream.read(size)
            if len(data) != size or hashlib.sha256(data).hexdigest() != checksum:
                raise ValueError(f"checksum mismatch for {name}")
            target.write_bytes(data)
            if (target.is_relative_to(root / "opt/d70/bin")
                    or target.is_relative_to(root / "opt/d70/python39/bin")
                    or name in ("/opt/d70/uv-home/.local/bin/uv", "/opt/d70/uv-home/.local/bin/uvx")):
                target.chmod(0o755)


def boot_files(pack, volume, packed):
    """Keep boot-only file ranges; verified copies on the mounted volume already have the same path."""
    with volume.open("rb") as source:
        entries = directory(source, volume)
    windows = json.loads((pack / "linux-tools.json").read_bytes())
    if "/usr/bin/python3" in windows and "/usr/bin/python" not in entries:
        windows.setdefault("/usr/bin/python", windows["/usr/bin/python3"])
    manifest, saved = {}, {}
    with (pack / "linux-tools.pack").open("rb") as source, packed.open("wb") as target:
        for name, pair in windows.items():
            offset, size = pair
            source.seek(offset)
            data = source.read(size)
            if len(data) != size:
                raise ValueError(f"incomplete boot file: {name}")
            if name in entries and entries[name][1:] == (size, hashlib.sha256(data).hexdigest()):
                continue
            key = (offset, size)
            if key not in saved:
                target.write(bytes(-target.tell() % 4096))
                saved[key] = [target.tell(), target.write(data)]
            manifest[name] = saved[key]
    return manifest


def terminal(work, job, out, kernel, timeout, volume, pack, program, *, compress_workspace=False):
    """Run a fixed Python check in the normal toolbox-mounted terminal scene."""
    from .reference_guests import GUEST_MEMORY_MIB, ROOT, run_logged

    packed = work / "linux-tools.pack"
    manifest = boot_files(pack, volume, packed)
    files = {"/verify/d70.py": program, "/verify/result": " " * 32768, "/tmp/pytest.log": "\n"}
    layout = job / "tests/.d70-snapshot/layout.json"
    writable = json.loads(layout.read_bytes())["files"] if layout.is_file() else {}
    binary_inputs = {}
    compressed = {}
    with volume.open("rb") as mounted:
        volume_entries = directory(mounted, volume)
    with packed.open("r+b") as stream:
        for path in sorted(job.rglob("*")):
            if not path.is_file():
                continue
            name = "/" + path.relative_to(job).as_posix()
            data = path.read_bytes()
            if compress_workspace and name.startswith("/app/") and len(data) >= 256 * 1024:
                # Only the grader receives these bytes. Verify the restored submission before pytest.
                source = f"/verify/packed-{len(compressed)}.gz"
                compressed[name] = (source, hashlib.sha256(data).hexdigest())
                files[name] = ""
                name, data = source, gzip.compress(data, compresslevel=6, mtime=0)
            if name in writable:
                project_file = "/opt/d70/project" + name
                archived = project_file if project_file in volume_entries else "/opt/d70/data/" + path.name
                entry = volume_entries.get(archived)
                if entry is not None and entry[1:] == (len(data), hashlib.sha256(data).hexdigest()):
                    files[name] = ""
                    binary_inputs[name] = archived
                    continue
                try:
                    files[name] = data.decode("utf-8")
                    continue
                except UnicodeDecodeError:
                    # The scene takes UTF-8 recipe entries. Restore binary data from a packed source.
                    files[name] = " " * len(data)
                    source = f"/verify/input-{len(binary_inputs)}"
                    binary_inputs[name] = source
                    name = source
            if name in manifest:
                offset, length = manifest[name]
                stream.seek(offset)
                if length == len(data) and stream.read(length) == data:
                    continue
            # Regular file inputs can include Parquet, ZIP or other binary artifacts.
            stream.seek(0, 2)
            stream.write(bytes(-stream.tell() % 4096))
            manifest[name] = [stream.tell(), stream.write(data)]
    if binary_inputs:
        files["/verify/d70.py"] = ("import shutil\n" + f"for target, source in {binary_inputs!r}.items():\n"
                                   "    shutil.copyfile(source, target)\n" + program)
    if compressed:
        restore = ("import gzip, hashlib\n" + f"for target, (source, expected) in {compressed!r}.items():\n"
                   "    with gzip.open(source, 'rb') as stream: data = stream.read()\n"
                   "    if hashlib.sha256(data).hexdigest() != expected: raise ValueError(target)\n"
                   "    with open(target, 'wb') as stream: stream.write(data)\n")
        files["/verify/d70.py"] = restore + files["/verify/d70.py"]
    index = work / "linux-tools.json"
    index.write_text(json.dumps(manifest))
    command = ("if [ -f /opt/d70/etc/openssl.cnf ]; then export OPENSSL_CONF=/opt/d70/etc/openssl.cnf; fi; "
               "export OPENBLAS_NUM_THREADS=1 OMP_NUM_THREADS=1 PYTHONPATH=/verifier.zip "
               "LD_LIBRARY_PATH=/lib/x86_64-linux-gnu:/opt/d70/replay/lib "
               "PATH=/opt/d70/bin:/usr/bin:/bin "
               "HF_HOME=/opt/d70/hf HF_HUB_OFFLINE=1 HF_DATASETS_OFFLINE=1 TOKENIZERS_PARALLELISM=false RAYON_NUM_THREADS=1 "
               "PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 PYTHONDONTWRITEBYTECODE=1 PYTHONHASHSEED=17 LC_ALL=C TMPDIR=/tmp\n"
               "exec /usr/bin/python3 -P -B /verify/d70.py")
    recipe = dict(name="d70-original", files=files, paths=["/verify/result"],
                  report_length=True, marker="D70_CHECK_END", command=command)
    case = work / "case.json"
    case.write_text(json.dumps(dict(count=1, first=0, recipes=[recipe])))
    disk = work / "objects.raw"
    with disk.open("wb") as stream:
        stream.truncate(192 << 20)
    size = sum(p.stat().st_size for p in (case, packed, index))
    if size > 32 << 20:
        return None, {"boot_bytes": size, "error": "case and boot pack exceed 32 MiB"}
    cmd = [ROOT / "tools/run-qemu.sh", "--scenario", "bench-terminal", "--no-forward", "--accel", "kvm",
           "--smp", "2", "--memory-mib", str(GUEST_MEMORY_MIB), "--kernel", kernel,
           "--timeout", str(timeout), "--disk", disk, "--tool-volume", volume,
           "--file", f"case={case}", "--file", f"linux-tools.pack={packed}", "--file", f"linux-tools.json={index}"]
    log = out / "console.log"
    rc = run_logged(cmd, log, timeout + 5)
    rows = [json.loads(line.split(": ", 1)[1]) for line in log.read_text(errors="replace").splitlines()
            if line.startswith("bench-terminal: {")]
    reports = [row["artifact"] for row in rows if row.get("artifact") is not None]
    info = dict(qemu_status=rc, boot_bytes=size, kernel_sha256=digest(kernel))
    if rc != 0 or len(reports) != 1:
        return None, dict(info, error=f"expected one guest report, received {len(reports)}; QEMU exited {rc}")
    return json.loads(reports[0]), info


WRITE_REPORT = """
raw = json.dumps(result, ensure_ascii=True).encode()
with open('/verify/result', 'wb') as stream:
    stream.write(raw)
print('D70_CHECK_END')
print(len(raw))
"""


def original(work, job, out, kernel, timeout, volume, pack, argv, *, compress_workspace=False):
    from .reference_guests import assessment

    program = """
import contextlib, io, json, os, sys
output = io.StringIO()
with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
    try:
        exec(BOOTSTRAP, {"__name__": "__main__"})
    except SystemExit as exc:
        status = exc.code
    except Exception:
        import traceback
        traceback.print_exc()
        status = 1
    else:
        status = 0
result = dict(status=status, output=output.getvalue()[-8000:])
"""
    pos = argv.index("-c")
    program = f"import sys\nsys.argv={['-c', *argv[pos + 2:]]!r}\nBOOTSTRAP={argv[pos + 1]!r}\n" + program + WRITE_REPORT
    report, info = terminal(work, job, out, kernel, timeout, volume, pack, program,
                            compress_workspace=compress_workspace)
    verdict = assessment(report["status"], report["output"]) if report else assessment(None, info["error"])
    return {**verdict, **info}
