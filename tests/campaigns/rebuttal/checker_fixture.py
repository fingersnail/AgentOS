"""Small content-addressed replay bundles for checker transport tests."""
from q1.file_plan import canonical, digest
from q1.recorded_plan import round_identity, script_digest
from q1.terminalbench import COMMIT


def write_checker_bundle(directory, source, *, outputs=(), reference=None, checker=None, command=None):
    blobs = directory / "blobs"
    blobs.mkdir(parents=True)

    def store(data):
        checksum = digest(data)
        (blobs / checksum).write_bytes(data)
        return checksum

    rounds = []
    if outputs or command is not None:
        ops = [dict(tool="declare_delivery", outputs=list(outputs))] if outputs else []
        if command is not None:
            ops.append(dict(tool="exec_command", arguments={"cmd": command}))
        rounds.append(dict(ordinal=0, status="complete", http_status=200,
                           operations=ops, **round_identity(canonical(ops))))
    rounds.append(dict(ordinal=len(rounds), status="complete", http_status=200,
                       operations=[dict(tool="complete")], **round_identity(b"complete")))
    script = dict(task="sum", commit=COMMIT, rounds=rounds, script_sha256=script_digest(rounds))
    pack = dict(task="sum", commit=COMMIT, schema=1, initial={}, oracle={},
                layout=dict(directories={}, files={}), provider_source=source,
                instruction=store(b"Add 1 and 2."), tool_volume_sha256=None)
    if checker is not None:
        pack["oracle"]["/tests/test_outputs.py"] = store(checker)
    if reference is not None:
        pack["reference_argv0_sha256"] = script["source_sha256"] = store(reference)
    pack["script"] = store(canonical(script))
    pack["blobs"] = sorted(p.name for p in blobs.iterdir())
    raw = canonical(pack)
    (directory / "bundle.json").write_bytes(raw)
    return digest(raw)
