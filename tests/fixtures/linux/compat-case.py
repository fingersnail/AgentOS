"""Prepare a linux-compat boot and its live Linux reference from the same files."""
import json
from pathlib import Path
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "tests/host/linux"))
from compat import CSV, case, run_host


def prepare(name, work):
    (work / "input.csv").write_bytes(CSV.read_bytes())
    (work / "empty").touch()
    if name in ("memory", "file-locks", "file-sharing", "file-windows"):
        program = work / name
        subprocess.run(["gcc", "-std=c11", "-O2", "-static", "-Wall", "-Wextra",
                        "-fno-builtin-memcpy", "-fno-builtin-memset",
                        Path(__file__).with_name(name + ".c"), "-o", program], check=True)
        argv = host_argv = [name]
        host_env = guest_env = {"LC_ALL": "C"}
        files, late = {}, {}
    else:
        program, argv, host_argv, host_env, guest_env, files, late = case(name, work)
    parallel = name == "threads"
    manifest = {"argv": argv, "envp": [f"{k}={v}" for k, v in guest_env.items()],
                "files": {k: path for k, (path, _) in files.items()}, "late": late, "cancel_threads": False,
                "paired": parallel, "profile": parallel,
                "workers": 2 if name in ("threads", "exit-group") else 1}
    boot_files = {k: str(path) for k, (_, path) in files.items()}
    if name == "file-windows":
        source = work / "window-source"
        source.write_bytes(bytes(4096))
        for path, size in (("primary", 256), ("neighbor", 384)):
            (work / path).write_bytes(bytes(size))
        host_argv = [name, "primary", "neighbor"]
        manifest["argv"] = [name, "/tmp/primary", "/tmp/neighbor", "/window-source"]
        manifest["local_windows"] = {"/tmp/primary": [17, 256], "/tmp/neighbor": [273, 384]}
        boot_files["window-source"] = str(source)
    config = work / "case.json"
    config.write_text(json.dumps(manifest))
    references = []
    for _ in range(2 if parallel else 1):
        result = run_host(name, host_argv, program, work, host_env, 20, None)
        if result.returncode != 0:
            raise RuntimeError(f"host {name} exited {result.returncode}: {result.stdout!r}")
        if name == "memory":
            lengths = (0, 1, 63, 64, 4095, 4096, 65537, 2 * 1024 * 1024)
            expected = "".join(f"memory-linux {length} 4\n" for length in lengths).encode()
            if result.stdout != expected:
                raise RuntimeError(f"host memory length coverage: expected {expected!r}, got {result.stdout!r}")
        references.append({"status": result.returncode, "bytes": list(result.stdout)})
    return {"files": {**boot_files, "program": str(program), "case": str(config)},
            "references": references, "late": list(late)}


if __name__ == "__main__":
    print(json.dumps(prepare(sys.argv[1], Path(sys.argv[2]))))
