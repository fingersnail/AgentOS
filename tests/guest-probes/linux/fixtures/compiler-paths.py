"""Run inside the Linux and wAgent compiler volumes with the same installed GCC."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

include = Path("/opt/d70/sysroot/usr/include")
arch = include / "x86_64-linux-gnu"

def identity(path):
    st = os.stat(path)
    return st.st_dev, st.st_ino

assert identity(include) != identity(arch)
cpp = subprocess.run(
    ["/opt/d70/bin/gcc", "-E", "-v", "-x", "c", "-"],
    input="#include <stdio.h>\n", text=True, capture_output=True,
)
if cpp.returncode:
    raise RuntimeError(cpp.stderr)
listing = cpp.stderr.split("#include <...> search starts here:\n", 1)[1].split("End of search list.", 1)[0]
directories = {identity(line.strip()) for line in listing.splitlines() if line.strip()}
assert {identity(include), identity(arch)} <= directories
print("GCC searched both system include directories", flush=True)

find = shutil.which("find")
command = [find] if find else ["/bin/busybox", "find"]
with tempfile.TemporaryDirectory() as work:
    for name in ("first/nested", "second/nested"):
        (Path(work) / name).mkdir(parents=True)
        (Path(work) / name / "marker").write_text("x")
    found = subprocess.run(command + [".", "-type", "f"], cwd=work, text=True, capture_output=True, check=True)
    assert sorted(found.stdout.splitlines()) == ["./first/nested/marker", "./second/nested/marker"]
print("find visited both nested files", flush=True)
raise SystemExit(0)
