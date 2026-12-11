"""Build mode-A logical rounds from the pinned upstream solutions, without executing them."""

import argparse
import csv
import json
import re
from pathlib import Path
from urllib.request import urlopen

import yaml

from .eligibility import paired_references
from .file_plan import canonical, digest
from .recorded_plan import round_identity, script_digest
from .terminalbench import COMMIT, REPO, verified
from .task_protocol import declaration

TESTS = Path(__file__).resolve().parents[1]
INDEX = TESTS / "fixtures/terminal-bench-solutions.json"


def shell_commands(source):
    from tree_sitter import Language, Parser
    import tree_sitter_bash

    root = Parser(Language(tree_sitter_bash.language())).parse(source).root_node
    if root.has_error:
        raise ValueError("Bash parser could not identify every command boundary")
    # A pipeline, compound, or conditional list needs one shell invocation. Here
    # documents belong to the redirection. Preserve the shell between invocations.
    commands = []
    for node in root.children:
        if node.type == "comment" or node.type == ";":
            continue
        if node.type == "&" and commands:
            commands[-1] += " &"
        elif node.is_named:
            commands.append(source[node.start_byte : node.end_byte].decode())
        else:
            raise ValueError(f"unsupported Bash separator {node.type!r}")
    if not commands:
        raise ValueError("empty Bash solution")
    return commands


def operation(command, *, single_command=False, workdir="/app"):
    # Shell builtins with a single literal redirection can use the file tool on
    # both systems. Keep expansion, pipelines and nonliteral paths in Bash.
    output_path = r"(?P<path>(?:/app/)?[A-Za-z0-9_.-]+)"
    echo = re.fullmatch(
        r'echo "(?P<text>[A-Za-z0-9 ,.!_-]*)" > ' + output_path, command
    )
    heredoc = re.fullmatch(
        r"cat << 'EOF' > " + output_path + r"\n(?P<text>.*?)\nEOF", command, re.S
    )
    if single_command and not heredoc:
        # An initial literal here-document resolves relative to the task's /app.
        heredoc = re.fullmatch(r"cat <<'EOF' > " + output_path + r"\n(?P<text>.*?)\nEOF", command, re.S)
    match = echo or heredoc
    if match:
        path = match["path"]
        if not path.startswith("/"):
            path = workdir + "/" + path
        return dict(
            tool="write_file", arguments=dict(path=path, text=match["text"] + "\n")
        )
    return dict(tool="exec_command", arguments=dict(cmd=command))


def assemble(task, path, data, blob):
    if not verified(data, blob):
        raise ValueError("solution bytes differ from the pinned Git blob")
    if path.endswith(".yaml"):
        commands = []
        for item in yaml.safe_load(data):
            if item.get("append_enter") is not True or item.get("block") is not True:
                raise ValueError("interactive keystrokes need a terminal adapter")
            commands.extend(shell_commands(item["command"].encode()))
    else:
        commands = shell_commands(data)
    outputs = json.loads(INDEX.read_bytes())["deliveries"].get(task)
    if not outputs:
        raise ValueError(f"{task}: missing declared output paths for this task")
    rounds = []
    for ordinal, command in enumerate(commands):
        logical = [operation(command, single_command=len(commands) == 1, workdir=declaration(task)["workdir"])]
        if ordinal == 0:
            logical.insert(
                0, dict(tool="declare_delivery", mode="ordinary", outputs=outputs)
            )
        rounds.append(
            dict(
                ordinal=ordinal,
                status="complete",
                http_status=None,
                source_command=command,
                operations=logical,
                **round_identity(canonical(logical)),
            )
        )
    rounds.append(
        dict(
            ordinal=len(commands),
            status="complete",
            http_status=None,
            operations=[{"tool": "complete"}],
            **round_identity(b"complete"),
        )
    )
    return dict(
        command_count=len(commands),
        schema=1,
        task=task,
        commit=COMMIT,
        provider_source="reference_solution",
        source_path=path,
        source_blob=blob,
        source_sha256=digest(data),
        rounds=rounds,
        script_sha256=script_digest(rounds),
        upstream_attempts=0,
        token_count_rule="logical-utf8-ceil4-v1",
        shell_state="one Bash session per task",
    )


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument(
        "--source", type=Path, required=True, help="root containing original-tasks/"
    )
    p.add_argument(
        "--references", type=Path, default=TESTS / "fixtures/t0324/references.json"
    )
    p.add_argument("--out", required=True, type=Path)
    p.add_argument(
        "--fetch", action="store_true", help="download missing verified solution blobs"
    )
    args = p.parse_args(argv)
    index = json.loads(INDEX.read_bytes())
    if index["commit"] != COMMIT:
        p.error("solution index belongs to another revision")
    names = paired_references(json.loads(args.references.read_bytes()))
    args.out.mkdir(parents=True, exist_ok=False)
    failed = False
    with (args.out / "tasks.csv").open("w", newline="") as stream:
        table = csv.writer(stream, lineterminator="\n")
        table.writerow(
            [
                "task",
                "source",
                "status",
                "commands",
                "rounds",
                "script_sha256",
                "reason",
            ]
        )
        for task in sorted(names):
            try:
                path, blob = index["solutions"][task]
                local = args.source / path
                if args.fetch and not local.is_file():
                    with urlopen(
                        f"https://raw.githubusercontent.com/{REPO}/{COMMIT}/{path}",
                        timeout=30,
                    ) as r:
                        data = r.read(4 << 20)
                    if not verified(data, blob):
                        raise ValueError("download does not match upstream Git blob")
                    local.parent.mkdir(parents=True, exist_ok=True)
                    local.write_bytes(data)
                plan = assemble(task, path, local.read_bytes(), blob)
                (args.out / (task + ".json")).write_bytes(canonical(plan) + b"\n")
                table.writerow(
                    [
                        task,
                        "reference_solution",
                        "generated",
                        plan["command_count"],
                        len(plan["rounds"]),
                        plan["script_sha256"],
                        "",
                    ]
                )
            except (OSError, KeyError, UnicodeError, ValueError, yaml.YAMLError) as exc:
                table.writerow(
                    [task, "reference_solution", "unavailable", "", "", "", str(exc)]
                )
                failed = True
    return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
