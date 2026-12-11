"""Count entries to the real remote TLB invalidation function during one guest munmap."""
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

from benchmarks.core import ROOT, require
from q1_trace import write
from structural_linux import VCPUS, linux_probe
from structural_sources import run


def symbols(elf, names, *, required=True):
    output = subprocess.check_output(["nm", "-C", elf], text=True)
    found = {}
    for line in output.splitlines():
        fields = line.split(maxsplit=2)
        if len(fields) == 3 and fields[2] in names:
            require(fields[2] not in found, "观测入口存在多个同名符号")
            found[fields[2]] = int(fields[0],16)
    if required:
        require(found.keys() == set(names), "ELF 缺少观测用符号 " + ", ".join(set(names)-found.keys()))
    return [found.get(n) for n in names]


def broadcasts(log, begin, end, invalidate, cpu):
    active = finished = False
    count = calibration = outside = 0
    with log.open() as stream:
        for line in stream:
            match = re.search(r"Trace (\d+): .*\[[^/]+/([0-9a-fA-F]+)/", line)
            if not match:
                continue
            lane, pc = int(match[1]), int(match[2],16)
            if pc == invalidate:
                calibration += 1
                if not active:
                    outside += 1
                elif lane == cpu:
                    count += 1
            elif pc == begin:
                require(not active and not finished and lane==cpu, "64 页 munmap 的开始标记异常")
                active = True
            elif pc == end:
                require(active and lane==cpu, "64 页 munmap 期间发生核迁移或缺少开始标记")
                active, finished = False, True
    require(finished and outside, "缺少完整的系统调用边界或窗口外的跨核失效校准")
    return count, calibration


def measure(path, kernel, sample):
    with tempfile.TemporaryDirectory(dir=path) as tmp:
        tmp = Path(tmp)
        exe = tmp/"user"
        require(run(path,sample,["gcc","-static","-O2","-pthread","-Wl,-Ttext-segment=0x18000000",
                    ROOT/"tests/fixtures/linux/unmap_count.c","-o",exe])==0, "编译 Linux 探针失败")
        begin,end = symbols(exe, ("unmap_begin","unmap_end"))
        symbol = "agent_base::smp::invalidate_others"
        invalidate, = symbols(kernel, (symbol,), required=False)
        extra = {}
        log = path/"blocks.log"
        if invalidate is not None:
            extra = {"STRUCTURAL_REAL_QEMU":shutil.which("qemu-system-x86_64") or "",
                     "STRUCTURAL_BLOCK_LOG":str(log), "STRUCTURAL_PC_FILTER":",".join(f"0x{pc:x}+1" for pc in (begin,end,invalidate)),
                     "PATH":str(ROOT/"tests/fixtures/unmap-count")+os.pathsep+os.environ["PATH"]}
        output = linux_probe(path, kernel, sample, exe, [], extra=extra,
                             accel="tcg" if invalidate is not None else "kvm")
    m = re.fullmatch(r"unmapped 64 pages on cpu (\d+) peer (\d+)",output)
    require(m and {int(m[1]),int(m[2])}=={0,1}, "缺少两核各自访问这 64 页的证据")
    receipt = dict(pages=64, cpus=VCPUS, participants=[int(m[1]), int(m[2])], affinity="PASS",
                   symbol=symbol, kernel_function=invalidate, markers=[begin,end], guest_output=output)
    sample["affinity"] = receipt
    if invalidate is None:
        write(path/"unmap.json", dict(receipt, broadcasts=None))
        raise ValueError("亲和及双核触页已通过，ELF 缺少观测用符号 " + symbol)
    count, calibration = broadcasts(log, begin, end, invalidate, int(m[1]))
    write(path/"unmap.json",dict(receipt, broadcasts=count, boot_invalidation_entries=calibration))
    return count
