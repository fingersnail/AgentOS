"""Prepare a new C5 terminal inventory from immutable Mode A bundles and native registrations."""

import argparse
import json
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
from q1.campaign_inputs import add_modes, materialize_bundle
from q1.file_plan import canonical
from q1.input_qualification import FROZEN_CHECKERS, WITHDRAWN, input_problem
from q1.reference_volume import digest
from q1.replay_bundle import validate
from q1.stage_terminal import check_mode, qualified_tasks


def mode_a_entries(manifest):
    if manifest.is_dir():
        pack = manifest / "bundle.json"
        if pack.is_file():
            if json.loads(pack.read_bytes()).get("native_steps"):
                raise ValueError(f"{manifest}: supply the ordinary Mode A recording")
            yield dict(bundle=str(manifest), sha256=digest(pack), modes=["A"])
            return
        for path in sorted(manifest.glob("*/bundle.json")):
            if not json.loads(path.read_bytes()).get("native_steps"):
                yield dict(bundle=str(path.parent), sha256=path.parent.name, modes=["A"])
    else:
        yield from (row for row in json.loads(manifest.read_bytes()) if "A" in row["modes"])


def native_receipt(evidence, task, bundle_sha, script_sha):
    reg = json.loads(evidence.with_name("registration.json").read_bytes())
    result = json.loads(evidence.read_bytes())
    if (reg["task"], reg["mode"], reg["bundle_sha256"], reg["script_sha256"]) != (task, "B", bundle_sha, script_sha):
        raise ValueError(f"{task}: native trial registration differs from the input registry")
    checks = result["first_checks"]
    if (result["task"] != task or result["mode"] != "B" or result["passed"] is not True
            or result["full_workspace_equal"] is not True or set(checks) != {"linux", "gateway"}
            or any(s["original"]["passed"] is not True or s["grader_exit"] != 0 for s in checks.values())
            or not checks["linux"]["workspace_sha256"]
            or checks["linux"]["workspace_sha256"] != checks["gateway"]["workspace_sha256"]):
        raise ValueError(f"{task}: Mode B requires both original checks and matching workspaces")
    return reg


def accepted_native_entries(root):
    registration = json.loads((root / "functional-inputs-01.json").read_bytes())
    for task, row in registration["tasks"].items():
        encodings = row["encodings"]
        if "B" not in encodings:
            continue
        sha = encodings["B"]["bundle_sha256"]
        folder = root / "functional-01"
        trial = folder / "trials" / (task + "-B")
        evidence = trial / "functional-result.json"
        native_receipt(evidence, task, sha, row["script_sha256"])
        plain = encodings["A"]["bundle_sha256"]
        bundle_root = folder / "bundles" / task
        mode_file = bundle_root / "modes.json"
        mode_rows = json.loads(mode_file.read_bytes())
        original, = [m for m in mode_rows if m["modes"] == ["A"] and m["sha256"] == plain]
        if original.get("volume"):
            volume = str((mode_file.parent / original["volume"]).resolve())
        else:
            volume = None
        yield dict(bundle=str(bundle_root / ("A-" + plain)), sha256=plain, volume=volume,
                   modes=["A"], accepted_mode_b_sha256=sha, script_sha256=row["script_sha256"],
                   acceptance=str(evidence), acceptance_sha256=digest(evidence))


def prepare(inventory, replacements, out, native_acceptance=None, volume_dirs=()):
    out = out.resolve()
    if out.exists():
        raise FileExistsError(f"use a new inventory directory: {out}")
    tasks = qualified_tasks()
    decisions = {task: {"candidates": []} for task in sorted(tasks)}
    selected, volumes = {}, {}
    manifests = [(path, mode_a_entries) for path in (inventory, *replacements)]
    if native_acceptance:
        manifests.append((native_acceptance, accepted_native_entries))
    for manifest, entries_for in manifests:
        manifest = manifest.resolve(strict=True)
        for item in entries_for(manifest):
            folder = (manifest.parent / item["bundle"]).resolve(strict=True)
            sha = item["sha256"]
            pack = validate(folder, sha)
            name, source = pack["task"], pack["provider_source"]
            if name not in tasks or source not in ("recorded", "reference_solution"):
                raise ValueError(f"{manifest}: unregistered terminal input {name}/{source}")
            script = json.loads((folder / "blobs" / pack["script"]).read_bytes())
            check_mode(pack, script, "A")
            candidate = dict(bundle_sha256=sha, source=source, script_sha256=script["script_sha256"],
                             inventory=str(manifest), bundle=str(folder))
            if "acceptance" in item:
                if script["script_sha256"] != item["script_sha256"]:
                    raise ValueError(f"{name}: accepted B and its companion A use different scripts")
                candidate.update(acceptance=item["acceptance"], acceptance_sha256=item["acceptance_sha256"])
            if source == "recorded":
                candidate["calls_sha256"] = script["calls_sha256"]
            decisions[name]["candidates"].append(candidate)
            issue = input_problem(pack, script)
            if issue:
                candidate.update(excluded=issue)
                if name in WITHDRAWN and source == "recorded":
                    candidate["historical_checkers"] = FROZEN_CHECKERS
                continue
            pin = pack["tool_volume_sha256"]
            volume = (manifest.parent / item["volume"]).resolve() if item.get("volume") else None
            if pin and (not volume or not volume.is_file()):
                volume = next((p / pin for p in volume_dirs if (p / pin).is_file()), None)
            if volume and volume not in volumes:
                volumes[volume] = digest(volume)
            if volumes.get(volume) != pack["tool_volume_sha256"]:
                raise ValueError(f"{name}: tool volume differs from the manifest")
            priority = 2 if "acceptance" in item else int(source == "recorded")
            if name in WITHDRAWN and source == "recorded" and script.get("independent_input"):
                priority += 2
            if name not in selected or priority >= selected[name][0]:
                selected[name] = priority, source, folder, sha, volume, item.get("accepted_mode_b_sha256"), pack

    entries = []
    out.parent.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=out.parent) as work:
        stage = Path(work) / "inventory"
        stage.mkdir()
        for name, decision in decisions.items():
            if name not in selected:
                decision["status"] = "missing-qualified-input"
                continue
            _, source, folder, sha, volume, accepted_b, pack = selected[name]
            plain = stage / name / ("A-" + sha)
            materialize_bundle(folder, plain, pack, (folder / "bundle.json").read_bytes())
            modes = add_modes(stage, plain, sha, volume)
            if accepted_b and not any(m["modes"] == ["B"] and m["sha256"] == accepted_b for m in modes):
                raise ValueError(f"{name}: current native registration differs from the accepted Mode B bundle")
            for entry in modes:
                path = Path(entry["bundle"])
                if path.is_relative_to(stage):
                    entry["bundle"] = str(path.relative_to(stage))
                entries.append(entry)
            decision.update(status="ready", source=source, mode_a_sha256=sha,
                            modes={m["modes"][0]: m["sha256"] for m in modes})
            if len(modes) == 1:
                decision["mode_b_reason"] = modes[0]["mode_b_reason"]
        (stage / "inventory.json").write_bytes(canonical(entries))
        (stage / "decisions.json").write_bytes(canonical(decisions))
        (stage / "adapter-commit").write_text(subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=Path(__file__).parent, text=True))
        stage.rename(out)
    missing = sorted(tasks - selected.keys())
    n_b = sum("B" in e["modes"] for e in entries)
    print(f"{out}: Mode A {len(selected)}/{len(tasks)}, Mode B {n_b}/{len(tasks)}")
    if missing:
        print("Awaiting qualified inputs: " + ", ".join(missing))
    return int(bool(missing))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--inventory", required=True, type=Path)
    parser.add_argument("--replacement", type=Path, action="append", default=[],
                        help="additional Mode A inventory with independently qualified inputs (repeatable)")
    parser.add_argument("--native-acceptance", type=Path,
                        help="B-step run containing functional-inputs-01.json and functional-01/trials")
    parser.add_argument("--volume-dir", type=Path, action="append", default=[],
                        help="directory of tool volumes named by SHA-256 (repeatable)")
    parser.add_argument("--out", required=True, type=Path, help="new version directory for inventory and decisions")
    args = parser.parse_args()
    raise SystemExit(prepare(args.inventory, args.replacement, args.out, args.native_acceptance, args.volume_dir))
