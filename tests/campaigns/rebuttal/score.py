"""Grade sealed campaign cells without taking a timing reservation or starting a capture."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace

from repro import ROOT, digest_file, finish_pair, read
from phases import score
from campaigns.rebuttal.quality_check import image_identity


def checkout(directory, expected):
    rev = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=directory, text=True).strip()
    if rev != expected or subprocess.check_output(
            ["git", "status", "--porcelain"], cwd=directory):
        raise ValueError(f"expected clean checker adapter {expected} at {directory}")


def run_cell(cell):
    def grade(work, plan):
        campaign = plan["kind"] == "campaign"
        root = cell.parents[1] if campaign else cell.parent
        reg_path = root / "registration.json"
        if digest_file(reg_path) != plan["registration_sha256"]:
            raise ValueError("registration differs from the sealed capture")
        reg = read(reg_path)
        checkout(Path(__file__).resolve().parents[3] if campaign else ROOT, reg["adapter_commit"])
        if "suite_commit" in reg:
            checkout(ROOT, reg["suite_commit"])
        assets = {k: Path(v) if v is not None else None for k, v in plan["assets"].items()}
        a = SimpleNamespace(**assets, slot=plan["slot"], timeout=plan["timeout"], idle_timeout=plan["idle_timeout"])
        if a.checker_image:
            if image_identity(a.checker_image) != reg["checker_image_sha256"]:
                raise ValueError("original checker image differs from registration")
            os.environ.update(REBUTTAL_CHECKER_IMAGE=str(a.checker_image),
                              REBUTTAL_CHECKER_SHA256=reg["checker_image_sha256"])
        os.environ.update(TMPDIR=str(work.parent), REBUTTAL_PHASE="grade")
        os.environ.pop("AGENT_OS_VM_RESERVED", None)
        os.environ.pop("REBUTTAL_CAPTURE_OWNER", None)
        if campaign:
            from campaign import execute_cell, prepare_home
            from freeze import verify
            # Original single-ELF registrations predate the stock/probe manifest.
            identity = plan["identity"]
            frozen = "kernel_build_sha256" in reg or "execution" in reg or "execution" in identity
            if frozen and verify(reg) != verify(identity):
                raise ValueError("capture kernel identity differs from registration")
            a.smoke = reg["smoke"]
            exp, key = plan["experiment"], plan["key"]
            if (cell.relative_to(root).parts != (exp, key)
                    or [exp, key, plan["arms"]] not in reg["jobs"]):
                raise ValueError("unregistered campaign cell or arm order")
            home = prepare_home(work.parent, a.cache)
            return execute_cell(a, work, plan, home, work.parent, "grade", {})
        if plan["kind"] != "repro" or cell.name != plan["task"] or cell.name not in reg["tasks"]:
            raise ValueError("unregistered reproduction cell")
        if digest_file(a.kernel) != reg["elf_sha256"]:
            raise ValueError("registered kernel changed")
        a.delay, a.category = reg["delay"], reg["category"]
        return finish_pair(a, work, plan)

    return score(cell, grade)


def cells(path):
    if (path / "capture-seal.json").is_file():
        return [path]
    reg = read(path / "registration.json")
    registered = ([path / exp / key for exp, key, _ in reg["jobs"]] if "jobs" in reg
                  else [path / task for task in reg["tasks"]])
    return [cell for cell in registered if (cell / "capture-seal.json").is_file()]


def main(path):
    selected = cells(path.resolve(strict=True))
    if not selected:
        raise ValueError(f"no sealed capture at {path}")
    success = True
    for cell in selected:
        try:
            success &= run_cell(cell)
        except (KeyError, OSError, RuntimeError, ValueError) as exc:
            print(f"{cell}: {exc}", file=sys.stderr)
            success = False
    return int(not success)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive_or_cell", type=Path)
    sys.exit(main(parser.parse_args().archive_or_cell))
