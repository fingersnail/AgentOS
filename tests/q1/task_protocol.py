"""Participant roots, working directory and grading entry of reviewed upstream tasks."""
from .reference_snapshot import snapshot_digest


PROJECTS = {
    "swe-bench-astropy-1": ("astropy", "astropy/modeling/tests/test_separable.py"),
    "swe-bench-astropy-2": ("astropy", "astropy/io/ascii/tests/test_qdp.py"),
    "swe-bench-fsspec": ("filesystem_spec", "fsspec/implementations/tests/test_dirfs.py"),
    "swe-bench-langcodes": ("langcodes", "langcodes/tests/test_language.py"),
}
EXTENDED = {*PROJECTS, "prove-plus-comm", "tree-directory-parser", "large-scale-text-editing", "3d-model-format-legacy", "form-filling", "hydra-debug-slurm-mode"}
# SHA-256 after applying the test patch embedded in each pinned run-tests.sh
# to the named file in its Dockerfile BASE_COMMIT, including newly added tests.
PATCHED_TESTS = {
    "swe-bench-astropy-1": "0ae714eb12e29aca35bae693b3e7f594f47e12135fca5e6b1f749b331430c762",
    "swe-bench-astropy-2": "27770300868866c8c1102e2e46628da274671a95f1d57f14e57cda23ddfcf481",
    "swe-bench-fsspec": "f8e9fd89f4a34ea25cf9a95b45a9debdec1aca95fa00e8e06321371f2496d32d",
    "swe-bench-langcodes": "e06650b974d31900327f920b1c3f50067675262cc7ee61605e48b0bc328e6bf8",
}


def declaration(task):
    if task in PROJECTS:
        project, target = PROJECTS[task]
        return dict(roots=["/app"], workdir="/app/" + project,
                    checker=dict(kind="upstream-shell", path="/tests/run-tests.sh",
                                 test_patch="/app/test_patch.diff", pytest_target=target))
    if task == "hydra-debug-slurm-mode":
        return dict(roots=["/app"], workdir="/app/src",
                    checker=dict(kind="pytest", path="/tests/test_outputs.py"))
    if task == "3d-model-format-legacy":
        return dict(roots=["/app", "/data"], workdir="/app",
                    checker=dict(kind="pytest", path="/tests/test_outputs.py",
                                 paths=["/tests/test_cmake.py", "/tests/test_outputs.py"]))
    coq = task == "prove-plus-comm"
    return dict(roots=["/workspace"] if coq else ["/app", "/data"],
                workdir="/workspace" if coq else "/app",
                checker=dict(kind="pytest", path="/tests/test_outputs.py"))


def directory_digests(roots, files, layout):
    result = {}
    for root in roots:
        prefix = root + "/"
        contents = {p: data for p, data in files.items() if p.startswith(prefix)}
        modes = {kind: {p: mode for p, mode in entries.items() if p == root or p.startswith(prefix)}
                 for kind, entries in layout.items()} if layout is not None else None
        result[root] = snapshot_digest(contents, modes)
    return result
