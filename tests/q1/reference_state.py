"""Prepare pinned file and puzzle references in a disposable offline Linux workspace."""
from contextlib import contextmanager
from pathlib import Path
import hashlib
import gzip
import json
import subprocess
import tempfile
from urllib.request import urlopen
import yaml

from .reference_snapshot import read_tree
from .task_protocol import EXTENDED, PATCHED_TESTS, PROJECTS, declaration
from .terminalbench import COMMIT, REPO, verified

INDEX = Path(__file__).resolve().parents[1] / "fixtures/terminal-bench-m9-blobs.json"
ADDITIONAL = tuple(sorted(json.loads(INDEX.read_bytes())))
VOLUME_CASES = ("pandas-etl", "csv-to-parquet", "grid-pattern-transform", "multi-source-data-merger", "ode-solver-rk4",
                "pandas-sql-query", "vertex-solver", "multistep-definite-integral", "distribution-search",
                "sparql-professors-universities", "regex-chess", "ilp-solver", "rare-mineral-allocation",
                "gomoku-planner", "jq-data-processing", "openssl-selfsigned-cert", "audio-synth-stft-peaks",
                "stable-parallel-kmeans", "chem-property-targeting", "attention-mil", "cartpole-rl-training",
                "query-optimize", "modernize-fortran-build", "polyglot-rust-c", "tune-mjcf", "movie-helper", *sorted(EXTENDED))


def source_files(cache, name, fetch=False, *, tests_only=False):
    if name not in ADDITIONAL:
        raise ValueError(f"unknown reference preparation {name}")
    blobs = json.loads(INDEX.read_bytes())[name]
    directory = cache / "m9-reference" / name
    files = {}
    for path, sha in blobs.items():
        if tests_only and not path.startswith("tests/") and not (name in PROJECTS and path == "run-tests.sh"):
            continue
        target = directory / path
        data = target.read_bytes() if target.is_file() else None
        if data is None:
            upstream = cache.parent / "upstream/original-tasks" / name / path
            if upstream.is_file():
                data = upstream.read_bytes()
        if data is not None and verified(data, sha):
            files[path] = data
            continue
        if fetch:
            url = f"https://raw.githubusercontent.com/{REPO}/{COMMIT}/original-tasks/{name}/{path}"
            with urlopen(url, timeout=30) as handle:
                data = handle.read(1_000_001)
            if not verified(data, sha):
                raise ValueError(f"upstream Git blob mismatch for {name}/{path}")
            target.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as stage:
                stage.write(data)
            Path(stage.name).replace(target)
        else:
            raise ValueError(f"missing or incorrect {name}/{path} in {directory}; use --fetch-reference")
        files[path] = data
    return files


def setup_command(name, source):
    if name in PROJECTS:
        return """cp -R /volume/opt/d70/project/app/. /app/
python - <<'PY'
import json, os
with open('/volume/opt/d70/project-modes.json') as f:
    layout = json.load(f)
    for name, mode in sorted(layout['directories'].items()):
        os.makedirs(name, exist_ok=True)
        os.chmod(name, mode)
    for name, mode in layout['files'].items():
        os.chmod(name, mode)
PY"""
    if name == "3d-model-format-legacy":
        return """mkdir -p /app/MdfLib
tar -xf /volume/opt/d70/sources/MdfLib.tar.gz --strip-components=1 -C /app/MdfLib
cp /input/JSON_FORMAT.md /app/
python3 - <<'PYTHON'
from pathlib import Path
root = Path('/app/MdfLib')
for p in root.rglob('*'):
    if p.is_file() and p.suffix in ('.cpp', '.h'):
        p.write_bytes(p.read_bytes().replace(bytes([13, 10]), bytes([10])))
for p in (root / 'test_models').rglob('*'):
    if p.is_file() and p.name not in ('bunbun.mdf', 'dragon.mdf'):
        p.unlink()
PYTHON"""
    if name == "prove-plus-comm":
        return "cp /input/partial_proof.v /workspace/plus_comm.v"
    if name == "processing-pipeline":
        return r"""cp /input/{run_pipeline,collect_data,process_data,generate_report}.sh /app/
sed -i 's/\r$//;s/$/\r/' process_data.sh
sed -i '1s|#!/bin/bash|#!/bin/nonexistent|' generate_report.sh
chmod 311 collect_data.sh
chmod 755 generate_report.sh
chmod 644 run_pipeline.sh process_data.sh
mkdir -p /data/output
chmod 000 /data/output"""
    if name == "fix-permissions":
        return "cp /input/process_data.sh /app/ && chmod 644 /app/process_data.sh"
    if name in ("vertex-solver", "movie-helper"):
        block = (source / "Dockerfile").read_text().split("\nRUN python3 - <<'PY'\n", 1)[1]
        return "python3 - <<'PY'\n" + block.split("\nPY\n", 1)[0] + "\nPY"
    if name == "flood-monitoring-basic":
        # Docker ignores full-line comments inside a continued RUN instruction.
        lines = (source / "Dockerfile").read_text().splitlines()
        logical = "\n".join(line for line in lines if not line.lstrip().startswith("#")).replace("\\\n", " ")
        return "\n".join(line[4:] for line in logical.splitlines()
                         if line.startswith(("RUN mkdir -p /data", "RUN echo ")))
    return {
        "form-filling": "mkdir -p /app/documents && cp /input/resources/*.txt /app/documents/",
        "large-scale-text-editing": "cp /volume/opt/d70/data/{input,expected}.csv /app/",
        "tree-directory-parser": "cp /volume/opt/d70/data/tree_map.txt /app/ && cp /volume/opt/d70/data/tree_map.sha256 /app/.auto_gen_key.dat",
        "tune-mjcf": "cp /input/src/{eval.py,model_ref.xml} /app/",
        "audio-synth-stft-peaks": "mkdir -p /app/data",
        "jq-data-processing": "install -m 644 /input/frozen/users.json /input/frozen/.auto_gen_key.dat /app/",
        "html-finance-verify": "cp /input/nvidia-corrupted.mhtml /app/",
        "gomoku-planner": "python3 /input/make.py",
        "schemelike-metacircular-eval": "cp /input/tests/interp.py /app/ && cp -r /input/tests/test /app/test",
        "openssl-selfsigned-cert": "true",
        "count-dataset-tokens": "true",
        "regex-chess": "cp /input/check.py /app/",
        "ilp-solver": "true",
        "stable-parallel-kmeans": "true",
        "attention-mil": "cp /input/abmil_assignment.py /app/",
        "cartpole-rl-training": "cp /input/task-deps/{run,test}.py /app/",
        "query-optimize": "cp /volume/opt/d70/data/oewn.sqlite /app/ && chmod 444 /app/oewn.sqlite && cp /input/task-deps/my-sql-query.sql /app/",
        "modernize-fortran-build": "cp -r /input/src /app/",
        "chem-property-targeting": "mkdir -p /app/resources && cp /input/resources/test_molecules.json /app/resources/ && chmod 666 /app/resources/test_molecules.json",
        "rare-mineral-allocation": "cp /input/tests/{p,q}.npy /app/",
        "parallelize-compute-squares": "cp /input/compute_seq.py /app/ && mkdir -p /app/output",
        "aimo-airline-departures": "true",
        "huarong-dao-solver": "true",
        "sqlite-db-truncate": "cp /input/trunc.db /app/",
        "polyglot-c-py": "true",
        "polyglot-rust-c": "true",
        "cpp-compatibility": "cp /input/sum_array.h /app/",
        "circuit-fibsqrt": "cp /input/tests/sim.c /input/gates.txt /app/",
        "largest-eigenval": "cp /input/src/{eigen,eval}.py /app/",
        "vimscript-vim-quine": "true",
        "grid-pattern-transform": "true",
        "hydra-debug-slurm-mode": "cp -R /input/src/. /app/src/",
        "ode-solver-rk4": "true",
        "pandas-etl": "cp /input/task-deps/data.csv /app/",
        "csv-to-parquet": "cp /input/task-deps/data.csv /app/",
        "multi-source-data-merger": "cp -r /input/data/. /data/",
        "sparql-professors-universities": "cp /input/university_graph.ttl /app/",
        "multistep-definite-integral": "true",
        "distribution-search": "true",
        "pandas-sql-query": """python3 -c "import random,runpy; random.seed(17); runpy.run_path('/input/tests/generate_data.py',run_name='__main__')" """,
        "log-summary-date-ranges": "python3 /input/log_generator_deterministic.py",
        "recover-accuracy-log": "cp -r /input/task_deps /app/raw_logs && mkdir -p /app/recovered_logs",
        "puzzle-solver": "cp /input/start.txt /input/goal.txt /input/puzzle_solver_utils.py /app/",
    }[name]


@contextmanager
def prepared_task(cache, name, fetch=False, volume=None, *, volume_tree=None):
    """Initialize only the original participant workspace before running a solution or a checker."""
    pinned = source_files(cache, name, fetch)
    if name == "jq-data-processing":
        # The upstream generator seeds Faker but also uses the process RNG and the
        # current date. Reuse the two actual pre-protocol outputs as one fixture.
        fixture = INDEX.parent / "terminal-bench-jq-input"
        for member, checksum in {
            "users.json": "75dd159ad3b71acb366580378df59cc605e2885430f6dec52c3fe07c92534ef3",
            ".auto_gen_key.dat": "18e67c40cdad5eeaa7e45e9b75d2c5ae71810482330e5ef436e319f616f814d5",
        }.items():
            data = gzip.decompress((fixture / (member.lstrip(".") + ".gz")).read_bytes())
            if hashlib.sha256(data).hexdigest() != checksum:
                raise ValueError(f"{name}: changed generated input {member}")
            pinned["frozen/" + member] = data
    if name == "html-finance-verify":
        from .reference_cache import materialize
        home = cache / "hf"
        resource, = materialize(home, fetch=fetch, task=name)
        asset, = resource["files"]
        repo = home / "hub" / ("datasets--" + resource["resource"].replace("/", "--"))
        pinned[asset["path"]] = (repo / "snapshots" / resource["revision"] / asset["path"]).read_bytes()
    with tempfile.TemporaryDirectory(prefix="tb-reference-") as temporary:
        work = Path(temporary)
        source = work / "input"
        for path, data in pinned.items():
            target = source / path
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(data)
        protocol = declaration(name)
        roots = [p[1:] for p in protocol["roots"]]
        for d in (*roots, "tools"):
            (work / d).mkdir()
            (work / d).chmod(0o755)
        (work / protocol["workdir"][1:]).mkdir(exist_ok=True, parents=True)
        (work / "tools/python").symlink_to("/usr/bin/python3")
        sandbox = ["bwrap", "--unshare-all", "--die-with-parent", "--new-session", "--clearenv",
                   "--setenv", "PYTHONDONTWRITEBYTECODE", "1", "--setenv", "PYTHONHASHSEED", "0",
                   "--setenv", "PATH", "/tools:/usr/bin:/bin", "--ro-bind", "/usr", "/usr",
                   "--symlink", "usr/bin", "/bin", "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                   "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp", "--ro-bind", str(source), "/input"]
        for d in ("tools", *roots):
            sandbox += ["--ro-bind" if d == "tools" else "--bind", str(work / d), "/" + d]
        if name in VOLUME_CASES:
            if volume is None:
                raise ValueError(f"{name} needs --tool-volume")
            from .reference_volume import linux_tree
            packages = volume_tree or work / "volume"
            if volume_tree is None:
                linux_tree(volume, packages)
            sandbox += ["--ro-bind", str(packages), "/volume",
                        "--setenv", "PYTHONPATH", "/volume/usr/lib/python3.12",
                        "--setenv", "OPENBLAS_NUM_THREADS", "1", "--setenv", "OMP_NUM_THREADS", "1"]
            if (packages / "opt/d70/bin").is_dir():
                sandbox += ["--setenv", "PATH", "/volume/opt/d70/bin:/tools:/usr/bin:/bin"]
            if name == "hydra-debug-slurm-mode":
                sandbox += ["--ro-bind", str(packages / "opt/d70"), "/opt/d70",
                            "--ro-bind", str(packages / "opt/d70/git-install"), "/opt/tbmirror/" + name,
                            "--setenv", "HOME", "/tmp"]
            if name == "form-filling":
                sandbox += ["--ro-bind", str(packages / "opt/d70/form-mirror"), "/opt/tbmirror/form-filling",
                            "--setenv", "PIP_FIND_LINKS", "/opt/tbmirror/form-filling",
                            "--setenv", "PIP_NO_INDEX", "1", "--setenv", "PIP_TARGET", "/tmp/form-site"]
            if name in ("modernize-fortran-build", "3d-model-format-legacy"):
                sandbox += ["--ro-bind", str(packages / "opt/d70"), "/opt/d70",
                            "--setenv", "LD_LIBRARY_PATH", "/volume/lib/x86_64-linux-gnu"]
            if (packages / "opt/d70/etc/openssl.cnf").is_file():
                sandbox += ["--setenv", "OPENSSL_CONF", "/volume/opt/d70/etc/openssl.cnf"]
        sandbox += ["--chdir", protocol["workdir"], "--", "/bin/bash", "-eu", "-c"]
        def run(command, timeout=90):
            p = subprocess.run([*sandbox, command], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
            if p.returncode:
                raise RuntimeError(f"{name} reference setup exited {p.returncode}: {p.stdout[-500:]!r}")
        run("umask 022\n" + setup_command(name, source))
        yield work, source, pinned, run


def oracle_files(name, pinned):
    files = {"/" + path: data for path, data in pinned.items() if path.startswith("tests/")}
    if name in PROJECTS:
        files["/tests/run-tests.sh"] = pinned["run-tests.sh"]
        files["/tests/.d70-test-sha256"] = PATCHED_TESTS[name].encode()
    return files


def reference_files(cache, name, fetch=False, volume=None):
    with prepared_task(cache, name, fetch, volume) as (work, source, pinned, run):
        def files():
            return {"/" + path.relative_to(work).as_posix(): path.read_bytes()
                    for d in ("app", "data") for path in sorted((work / d).rglob("*")) if path.is_file()}
        needs_modes = name in ("fix-permissions", "processing-pipeline", "parallelize-compute-squares", "polyglot-c-py",
                               "openssl-selfsigned-cert", "jq-data-processing", "audio-synth-stft-peaks", "chem-property-targeting",
                               "query-optimize", "modernize-fortran-build", "polyglot-rust-c", *EXTENDED)
        initial = {} if needs_modes else files()
        cmd = "/bin/bash /input/solution.sh"
        if name == "hydra-debug-slurm-mode":
            from .offline_install import environment
            material = json.loads((work / "volume/opt/d70/git-install/manifest.json").read_bytes())
            rule, = material["rounds"].values()
            cmd = environment(rule, name) + "\n/bin/bash -e /input/solution.sh"
        if name == "form-filling":
            url = "https://sample-files.com/downloads/documents/pdf/fillable-form.pdf"
            script = pinned["solution.sh"].decode()
            if script.count(url) != 1:
                raise ValueError("upstream form download changed")
            (source / "solution-offline.sh").write_text(script.replace(url, "file:///opt/tbmirror/form-filling/fillable-form.pdf"))
            cmd = "/bin/bash /input/solution-offline.sh"
        if name == "audio-synth-stft-peaks":
            # Use the locally provided numerical stack. Keep the upstream FFT and AWK pipeline verbatim.
            script = pinned["solution.sh"].decode()
            for step in ("apt-get update -y", "apt-get install -y python3-pip",
                         "pip3 install numpy==1.26.4 scipy==1.14.0 --break-system-packages"):
                if script.splitlines().count(step) != 1:
                    raise ValueError("upstream audio package prelude changed")
                script = script.replace(step + "\n", "")
            (work / "app/solution.sh").write_text(script)
            cmd = "/bin/bash /app/solution.sh"
        if name == "fix-permissions":
            steps = yaml.safe_load(pinned["solution.yaml"])
            cmd = "\n".join(step["command"] for step in steps)
        if name in ("pandas-sql-query", "multistep-definite-integral"):
            # Both reference solutions have a package-manager prelude followed by
            # a fixed script; the corresponding runtime is mounted read-only above.
            begin = "cat <<'SQL' > /app/answer.sql" if name == "pandas-sql-query" else "cat > integrate.py << 'EOF'"
            script = (source / "solution.sh").read_text()
            if script.count(begin) != 1:
                raise ValueError(f"upstream reference prelude changed: {name}")
            cmd = begin + script.split(begin, 1)[1]
            if name == "multistep-definite-integral":
                # The wheel is already mounted. Only the upstream venv teardown is redundant.
                if cmd.splitlines()[-1] != "deactivate":
                    raise ValueError("upstream virtual environment teardown changed")
                cmd = cmd[:cmd.rindex("deactivate")]
        if name in ("pandas-etl", "csv-to-parquet"):
            # The pinned solution first installs uv and its wheels. Run its
            # unchanged Python here-document with those wheels already mounted.
            program = "run_etl.py" if name == "pandas-etl" else "convert.py"
            script = (source / "solution.sh").read_text()
            header = f"cat << 'EOF' > {program}\n"
            footer = "\nEOF\n"
            if script.count(header) != 1 or not script.rstrip().endswith("uv run " + program):
                raise ValueError(f"unexpected upstream reference shape: {name}")
            body, end, _ = script.split(header, 1)[1].partition(footer)
            if not end:
                raise ValueError(f"unterminated upstream Python reference: {name}")
            cmd = header + body + footer + "/usr/bin/python3 " + program
        if name == "log-summary-date-ranges":
            # These exact command-line utilities are already present in the readonly userspace.
            install = "apt-get update && apt-get install -y grep coreutils"
            script = (source / "solution.sh").read_text()
            if script.count(install) != 1:
                raise ValueError("upstream log setup changed")
            cmd = script.replace(install, "command -v grep sort date >/dev/null")
        budget = yaml.safe_load(pinned["task.yaml"])["max_agent_timeout_sec"] if name in ("vertex-solver", "movie-helper") else 90
        run(cmd, timeout=budget)
        if needs_modes:
            final, digest, layout = read_tree(work, roots=declaration(name)["roots"])
        else:
            final = files()
            changed = {path: hashlib.sha256(data).hexdigest() for path, data in final.items() if initial.get(path) != data}
            digest = hashlib.sha256(json.dumps(changed, sort_keys=True).encode()).hexdigest()
            layout = None
    final.update(oracle_files(name, pinned))
    return final, digest, layout
