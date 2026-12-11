"""Materialize the Q371 pinned public Hugging Face snapshots for offline guests."""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from urllib.request import urlopen

from .terminalbench import verified

CATALOG = Path(__file__).resolve().parents[1] / "fixtures/t0324/snapshot-candidates.json"


def matches(data, spec):
    if len(data) != spec["size"]:
        return False
    if "lfs_sha256" in spec:
        return hashlib.sha256(data).hexdigest() == spec["lfs_sha256"]
    return verified(data, spec["git_blob"])


def materialize(root, *, fetch=False, task="count-dataset-tokens"):
    resources = []
    for resource in json.loads(CATALOG.read_bytes())["resources"]:
        if resource["task"] != task:
            continue
        base, revision = resource["url"].split("/tree/")
        if not base.startswith("https://huggingface.co/") or resource["revision"] != revision:
            raise ValueError(f"invalid pinned source for {resource['resource']}")
        prefix = "datasets" if base.startswith("https://huggingface.co/datasets/") else "models"
        repo = root / "hub" / (prefix + "--" + resource["resource"].replace("/", "--"))
        files = []
        for spec in resource["files"]:
            path = repo / "snapshots" / revision / spec["path"]
            url = f"{base}/resolve/{revision}/{spec['path']}"
            data = path.read_bytes() if path.exists() else None
            if data is None or not matches(data, spec):
                if not fetch:
                    raise ValueError(f"missing or invalid pinned file: {path}")
                for _ in range(2):
                    with urlopen(url, timeout=45) as response:
                        data = response.read(spec["size"] + 1)
                    if matches(data, spec):
                        break
                else:
                    raise ValueError(f"upstream content differs from its pinned object at {url}")
                path.parent.mkdir(parents=True, exist_ok=True)
                with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as stage:
                    stage.write(data)
                Path(stage.name).replace(path)
            files.append(dict(path=spec["path"], url=url, bytes=len(data), sha256=hashlib.sha256(data).hexdigest()))
        (repo / "refs").mkdir(parents=True, exist_ok=True)
        (repo / "refs/main").write_text(revision)
        resources.append(dict(resource=resource["resource"], revision=revision, files=files))
    return resources


def build_volume(root, resources, base, tokenizer_site, output):
    from .reference_volume import linux_tree

    with tempfile.TemporaryDirectory(dir=output.parent) as temp:
        tree = Path(temp)
        linux_tree(base, tree)
        cache = tree / "opt/d70/hf"
        for resource in resources:
            prefix = "datasets" if "/datasets/" in resource["files"][0]["url"] else "models"
            repo = Path("hub") / (prefix + "--" + resource["resource"].replace("/", "--"))
            for rel in [Path("refs/main"), *(Path("snapshots") / resource["revision"] / f["path"] for f in resource["files"])]:
                path = cache / repo / rel
                path.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(root / repo / rel, path)
        (cache / "resources.json").write_text(json.dumps(resources, indent=2) + "\n")
        site = tree / "usr/lib/python3.12"
        info, = tokenizer_site.glob("tokenizers-*.dist-info")
        for name in ("tokenizers", info.name):
            shutil.copytree(tokenizer_site / name, site / name, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
        tool = Path(__file__).resolve().parents[2] / "tools/make-tool-volume.py"
        subprocess.run([sys.executable, tool, tree, output.resolve()], check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path, help="private HF_HOME to prepare")
    parser.add_argument("--fetch", action="store_true", help="fetch missing or mismatched pinned files")
    parser.add_argument("--base-volume", type=Path, help="T0325 PyArrow volume")
    parser.add_argument("--tokenizers-site", type=Path, help="parent of the tokenizers module and its dist-info")
    parser.add_argument("--output-volume", type=Path)
    args = parser.parse_args()
    if any((args.base_volume, args.tokenizers_site, args.output_volume)) and not all(
            (args.base_volume, args.tokenizers_site, args.output_volume)):
        parser.error("volume construction needs --base-volume, --tokenizers-site and --output-volume")
    resources = materialize(args.root, fetch=args.fetch)
    target = args.root / "resources.json"
    target.write_text(json.dumps(resources, indent=2) + "\n")
    if args.output_volume:
        build_volume(args.root, resources, args.base_volume, args.tokenizers_site, args.output_volume)
    print(f"{sum(f['bytes'] for r in resources for f in r['files'])} verified bytes in {target}")
