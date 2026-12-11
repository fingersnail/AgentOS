"""Freeze the formal kernel and host placement used for every M8 observation."""
import json
import os
from pathlib import Path
import shutil
import subprocess

from benchmarks.artifacts import digest_file as digest, save_json as save
from benchmarks.core import ROOT, require

PROBE = "agent-probe-kernel"
BUILD = ("cargo", "build", "-j", os.environ.get("CARGO_BUILD_JOBS", "6"), "--locked", "--release",
         "--no-default-features", "--features", "m8",
         "--target", "x86_64-unknown-none", "--manifest-path", "tests/guest-probes/Cargo.toml", "--bin", PROBE,
         "--message-format=json-render-diagnostics")


def freeze(folder):
    binary = folder / "kernel.elf"
    with (folder / "build.log").open("w") as log:
        process = subprocess.run(BUILD, cwd=ROOT, stdout=subprocess.PIPE, stderr=log, text=True)
        require(process.returncode == 0, f"release 构建失败，见 {log.name}")
    artifacts = [json.loads(line) for line in process.stdout.splitlines() if line.strip()]
    for row in artifacts:
        if row.get("reason") == "compiler-artifact" and "diagnostics" in row["features"]:
            raise ValueError(f"release 构建启用了 diagnostics: {row['package_id']}")
    candidates = [a for a in artifacts if a.get("executable") and a["target"]["name"] == PROBE
                  and a["target"]["kind"] == ["bin"]]
    require(len(candidates) == 1, f"Cargo 没有返回唯一的 {PROBE}")
    artifact, = candidates
    require(not artifact["profile"]["debug_assertions"] and not artifact["profile"]["test"]
            and str(artifact["profile"]["opt_level"]) != "0",
            "Cargo 返回的内核未优化、启用了 debug assertions 或测试配置")
    shutil.copyfile(artifact["executable"], binary)
    metadata = dict(argv=BUILD, source=subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(), features=artifact["features"],
        profile=artifact["profile"], target=PROBE, elf=binary.name, sha256=digest(binary),
        wait_diagnostics=b"no-switch-wait: " in binary.read_bytes())
    metadata["toolchain"] = subprocess.check_output(["rustc", "-Vv"], cwd=ROOT, text=True).strip()
    metadata["source_changes"] = subprocess.check_output(
        ["git", "status", "--short"], cwd=ROOT, text=True).splitlines()
    save(folder / "build.json", metadata)
    return binary, metadata


def cpu_map(value):
    allowed = sorted(os.sched_getaffinity(0))
    groups = {cpu: Path(f"/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list").read_text().strip()
              for cpu in allowed}
    if value is not None:
        cpus = [int(part) for part in value.split(",")]
        require(len(cpus) == 8 and all(c in groups for c in cpus) and len({groups[c] for c in cpus}) == 8,
                "--vcpu-map 需要八个可用且属于不同物理核的 CPU")
        return cpus
    leased = {line.split("@agent-os-qemu-core-v1-", 1)[1].strip()
              for line in Path("/proc/net/unix").read_text().splitlines() if "@agent-os-qemu-core-v1-" in line}
    available = {}
    for cpu, group in groups.items():
        if group not in leased:
            available.setdefault(group, cpu)
    require(len(available) >= 8, f"仅有 {len(available)} 个未租用的物理核，正式运行需要 8 个")
    return list(available.values())[:8]


def check_placement(report, cpus):
    placement = (report or {}).get("placement", {})
    require(placement.get("requested") == "fixed" and placement.get("mode") == "pinned"
            and placement.get("assigned") == cpus and not placement.get("fallback"),
            f"vCPU 固定映射不符，期望 {cpus}，实际 {placement}")
    require(sorted(v["cpu"] for v in report.get("vcpus", [])) == list(range(8)), "缺少八核记录")
