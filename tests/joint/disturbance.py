"""D71 provenance for measured arms, including receipts from older drivers."""
import json

from benchmarks.host_load import assess_load


def read(path):
    return json.loads(path.read_bytes())


def classify(path, row):
    if "d71" in row:
        return row["d71"]
    old = row.get("host_class", "unknown")
    causes = list(row.get("d71_causes", []))
    # Frozen M8 drivers can predate D71. The outer samples still span their
    # single emulator and its measured user+system time is in guest/trial.json.
    outer = path / "before.json"
    if outer.is_file() and (path / "after.json").is_file():
        before = read(outer).get("d38", {})
        after = read(path / "after.json").get("d38", {})
        if before.get("cpu_sample") and after.get("cpu_sample"):
            for trial in [path / "guest/trial.json", path / "startup.json", *sorted(path.glob("boot-*/trial.json"))]:
                if not trial.is_file():
                    continue
                raw = read(trial)
                evidence = (raw.get("host") or raw.get("d38") or {}).get("d71")
                if evidence is None and raw.get("qemu"):
                    evidence = assess_load(before, after, raw["qemu"], len(row.get("measurement_cpus", [])))
                for cause in (evidence or {}).get("causes", []):
                    causes.append(dict(cause, receipt=str(trial.relative_to(path))))
    return dict(previous=old, status="disturbed" if causes else "clean", causes=causes)


def needs_repeat(paths):
    for path in paths:
        receipt = path / "receipt.json"
        if receipt.is_file():
            row = read(receipt)
            if row.get("status") in ("OK", "COLLECTED") and classify(path, row)["causes"]:
                return True
    return False
