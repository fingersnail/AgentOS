"""Collect bounded disk traces from the same Q4 endpoints in both guest builds."""

from collections import Counter
import gzip
import json
import subprocess

from benchmarks.environments import environment_ops, recovery
from benchmarks.guest import trace_batch
from .host import assess_launcher, runner_script, snapshot
from .images import save


def values(name, records, params, seed):
    (outcome,) = [r for r in records if r["kind"] == "outcome"]
    if name.startswith("missing-"):
        samples = [
            recovery([r, outcome], params, seed)["missing_to_finish_ns"]
            for r in records
            if r["kind"] == "recovery"
        ]
        if len(samples) != params["joint_reps"]:
            raise ValueError("wrong number of complete recoveries")
        return samples
    verified = environment_ops(records, params, seed)
    if name == "new-binding":
        return verified["cross_call_ns"]
    drives = [r for r in records if r["kind"] == "env-drive"]
    if [r["i"] for r in drives] != list(range(params["iterations"] + 1)) or any(
        r["result"] != seed + 7 or r["warmup"] != (r["i"] == 0) for r in drives
    ):
        raise ValueError("incomplete or incorrect hot drives")
    durations = [r["drive"][1] - r["drive"][0] for r in drives[1:]]
    if min(durations) < 0:
        raise ValueError("drive timestamp order")
    return durations


def measure_q4(case, folder, elf, cpus, timeout):
    name, seed = case["name"], case["seeds"][0]
    missing = name.startswith("missing-")
    operation = "q4-missing" if missing else "q4-operations"
    field = case["gates"][0]["field"]
    bins, classes = Counter(), []
    collected = 0
    per_boot = case.get("samples_per_boot", 16 if missing else 128)
    if type(per_boot) is not int or per_boot < 1:
        raise ValueError("samples_per_boot must be a positive integer")
    while collected < case["samples"]:
        count = min(per_boot, case["samples"] - collected)
        params = (
            dict(blocks=8, work=1024, failure=name.removeprefix("missing-"), joint_reps=count, repetitions=count)
            if missing
            else dict(iterations=count)
        )
        part = folder / f"boot-{len(classes) + 1:03d}"
        part.mkdir()
        scratch = part / "trace.img"
        with scratch.open("xb") as stream:
            stream.truncate(16 << 20)
        config = part / "boot.conf"
        config.write_text(
            f"BENCH_CASE={operation}\nBENCH_VARIANT=full\nBENCH_TRACE=disk\nBENCH_SEED={seed}\n"
            + "BENCH_PARAMS="
            + json.dumps(params, separators=(",", ":"))
            + "\n"
            + ("SCHEDULER_POLICY=dependency\n" if missing else "")
        )
        cmd = [
            runner_script(part, cpus),
            "--kernel",
            elf["path"],
            "--accel",
            "kvm",
            "--smp",
            "8",
            "--scenario",
            "bench-q4",
            "--memory-mib",
            "2048",
            "--scratch-disk",
            str(scratch),
            "--config",
            str(config),
            "--no-forward",
            "--timeout",
            str(timeout),
        ]
        before = snapshot(part)
        with (part / "serial.log").open("w") as log:
            rc = subprocess.run(cmd, stdout=log, timeout=timeout + 60).returncode
        after = snapshot(part)
        host = assess_launcher(part, cpus, before["d38"], after["d38"])
        save(part / "trial.json", dict(argv=cmd, before=before, after=after, **host, returncode=rc))
        classes.append(host["host"]["status"])
        serial = (part / "serial.log").read_text(errors="replace").splitlines()
        if rc or "bench-q4: ok" not in serial:
            raise ValueError(f"{part.name}: guest exit {rc}, missing bench-q4: ok")
        (end,) = [json.loads(s[7:]) for s in serial if s.startswith("m5 end ")]
        inline = [json.loads(s[10:]) for s in serial if s.startswith("m5 record ")]
        records, _ = trace_batch(
            scratch, inline, end, dict(case=operation, seed=seed, params=params, variant="full"), "disk"
        )
        with gzip.open(part / "trace.jsonl.gz", "wt") as file:
            for row in records:
                file.write(json.dumps(row, separators=(",", ":")) + "\n")
        sample = values(name, records, params, seed)
        bins.update(sample)
        collected += len(sample)
        scratch.unlink()
    status = "disturbed" if "disturbed" in classes else ("unknown" if "unknown" in classes else "clean")
    return dict(status="OK", host_class=status, subboot_classes=classes, bins={field: bins}, semantics=[])
