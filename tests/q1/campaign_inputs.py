"""Prepare immutable E1 bundles from the real campaign and pinned reference fallbacks."""
import argparse
import csv
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace

from .eligibility import COHORT, BATCH2, METADATA_ONLY, REPLAY_EVIDENCE, approved_cohort
from .file_plan import canonical, digest
from .reference_volume import digest as file_digest
from .replay_bundle import build, validate
from .stage_terminal import check_mode
from .terminalbench import CACHE

ROOT = Path(__file__).resolve().parents[2]
NATIVE = REPLAY_EVIDENCE / "guest-probes/workloads/terminal/native"
LEDGER = ROOT / "tests/fixtures/t0337/tasks.csv"


def native_file(name, script, recorded):
    candidates = [NATIVE / (name + ".json")]
    if recorded:
        candidates = [p for p in sorted(NATIVE.glob(name + "-*.json")) if script[:8] in p.stem]
    for path in candidates:
        if path.is_file() and json.loads(path.read_bytes()).get("script_sha256") == script:
            return path
    return None


def materialize_bundle(source, dest, pack, manifest):
    (dest / "blobs").mkdir(parents=True)
    for blob in pack["blobs"]:
        src = source / "blobs" / blob
        try:
            os.link(src, dest / "blobs" / blob)
        except OSError:
            from shutil import copyfile
            copyfile(src, dest / "blobs" / blob)
    (dest / "bundle.json").write_bytes(manifest)


def add_modes(out, folder, sha, volume):
    pack = validate(folder, sha)
    script = json.loads((folder / "blobs" / pack["script"]).read_bytes())
    check_mode(pack, script, "A")
    name = pack["task"]
    entry = dict(bundle=str(folder.resolve()), sha256=sha, modes=["A"],
                 volume=str(volume.resolve()) if volume else None, task=name, source=pack["provider_source"])
    native = native_file(name, script["script_sha256"], pack["provider_source"] == "recorded")
    if native is None:
        entry["mode_b_reason"] = "no registered native steps for this script digest"
        return [entry]
    replacement = json.loads(native.read_bytes())
    if replacement.get("mode_b", True) is False:
        entry["mode_b_reason"] = "registered steps exclude mode B under Q546"
        return [entry]
    native_pack = dict(pack, native_steps=replacement["steps"])
    data = canonical(native_pack)
    dest = out / name / ("B-" + digest(data))
    dest.parent.mkdir(parents=True, exist_ok=True)
    if not dest.exists():
        with TemporaryDirectory(dir=dest.parent) as tmp:
            staged = Path(tmp) / "bundle"
            materialize_bundle(folder, staged, pack, data)
            validate(staged, digest(data))
            check_mode(native_pack, script, "B")
            staged.rename(dest)
    validate(dest, digest(data))
    return [entry, dict(entry, bundle=str(dest.resolve()), sha256=digest(data), modes=["B"],
                        native_sha256=file_digest(native), native=str(native))]


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--campaign", required=True, type=Path)
    p.add_argument("--cache", type=Path, default=CACHE)
    p.add_argument("--volume", action="append", type=Path, default=[])
    p.add_argument("--references", type=Path, help="inventory of the A bundles that passed original D70 qualification")
    p.add_argument("--out", required=True, type=Path)
    args = p.parse_args()
    out = args.out.resolve()
    out.mkdir(parents=True, mode=0o700, exist_ok=True)
    volumes = {file_digest(v): v for v in args.volume}
    cohort = {r["task"]: r for path in (COHORT, BATCH2) for r in approved_cohort(path)["tasks"]}
    with LEDGER.open() as stream:
        eligible = {r["task"] for r in csv.DictReader(stream) if r["paired_replay"] == "True"}
    references = {}
    if args.references:
        for item in json.loads(args.references.read_bytes()):
            if "A" in item["modes"]:
                path = (args.references.parent / item["bundle"]).resolve(strict=True)
                pack = validate(path, item["sha256"])
                if pack["provider_source"] == "reference_solution":
                    references[pack["task"]] = (path, item["sha256"])
    inventory, decisions = [], []
    for name in sorted(eligible | cohort.keys()):
        row = dict(task=name, qualified=name in eligible)
        decisions.append(row)
        if name in METADATA_ONLY:
            row["reason"] = "metadata only"
            continue
        source = args.campaign / name
        recorded = source / "recording.json"
        selected = None
        if recorded.is_file() and name in cohort:
            r = json.loads(recorded.read_bytes())
            row.update(recording_sha256=file_digest(recorded), original_checks={s: c["passed"] for s,c in r["checks"].items()},
                       upstream_attempts=r["upstream_attempts"])
            pinned = cohort[name]["tool_volume_sha256"]
            if pinned and pinned not in volumes:
                row["reason"] = "registered tool volume unavailable"
            else:
                folder = out / name / ("A-" + row["recording_sha256"])
                try:
                    if folder.exists():
                        sha = file_digest(folder / "bundle.json")
                        pack = validate(folder, sha)
                        old = json.loads((folder / "blobs" / pack["script"]).read_bytes())
                        if old["calls_sha256"] != r["calls_sha256"]:
                            raise ValueError("cached recording differs")
                    else:
                        sha = build(SimpleNamespace(task=name, recording=source, out=folder, tool_volume=volumes.get(pinned),
                                                   cache=args.cache, fetch_reference=False))
                    selected = folder, sha, volumes.get(pinned)
                except (ValueError, OSError, KeyError, TypeError) as error:
                    row["reason"] = "offline adapter rejected recording"
                    row["diagnostic"] = str(error)[:300]
        else:
            row["reason"] = "recording unavailable"
        if selected is None and name in references:
            folder, sha = references[name]
            pin = json.loads((folder / "bundle.json").read_bytes())["tool_volume_sha256"]
            if not pin or pin in volumes:
                selected = folder, sha, volumes.get(pin)
        if selected is not None:
            entries = add_modes(out, *selected)
            row.update(source=entries[0]["source"], modes=[e["modes"][0] for e in entries])
            if len(entries) == 1:
                row["mode_b_reason"] = entries[0]["mode_b_reason"]
            if name in eligible:
                inventory.extend(entries)
    for filename, data in (("inventory.json", inventory), ("decisions.json", decisions)):
        temp = out / (filename + ".new")
        temp.write_bytes(canonical(data))
        temp.replace(out / filename)
    print(f"{len(inventory)} registered points across {len({e['task'] for e in inventory})}/{len(eligible)} eligible tasks")
    return int(any(r["qualified"] and "source" not in r for r in decisions))


if __name__ == "__main__":
    raise SystemExit(main())
