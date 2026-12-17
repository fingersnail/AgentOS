#!/usr/bin/env python3
"""Read an offline registration in place. Never evaluate workload code."""
import argparse
import ast
from collections import Counter
import csv
from hashlib import sha256
import json
import os
from pathlib import Path, PurePosixPath
import re
import shlex
import warnings

from tree_sitter import Language, Parser
import tree_sitter_bash


SHELL = Parser(Language(tree_sitter_bash.language()))
INTERPRETERS = {"sh", "bash", "dash"}
PYTHON = {"python", "python3"}
CALLS = {"exec_command", "declare_delivery", "write_file", "write_stdin", "view_image",
         "complete", "message"}
LANGUAGES = {".py": "python", ".sh": "bash", ".bash": "bash", ".vim": "vim",
             ".sql": "sql", ".v": "coq", ".scm": "scheme", ".f90": "fortran"}
SPAWN = {"system", "popen", "Popen", "run", "call", "check_call", "check_output",
         "getoutput", "getstatusoutput", "create_subprocess_shell", "create_subprocess_exec",
         "execv", "execvp", "execve", "spawnv", "spawnvp", "posix_spawn"}
MAX_DEPTH = 16


def digest(data):
    return sha256(data).hexdigest()


def canonical(data):
    return json.dumps(data, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()


def require(ok, context):
    if not ok:
        raise ValueError(context)


def read_bundle(row):
    for location in json.loads(row["original_locations"]):
        root = Path(location)
        manifest = root / "bundle.json"
        if not manifest.is_file():
            continue
        raw = manifest.read_bytes()
        if digest(raw) != row["bundle_sha256"]:
            continue
        pack = json.loads(raw)
        require(pack["task"] == row["task"] and pack["provider_source"] == row["source"],
                "unexpected participant or provider")
        script = json.loads(blob(root, pack["script"]))
        sequence = [dict(status=r["status"], http_status=r["http_status"],
                         logical_sha256=r.get("logical_sha256")) for r in script["rounds"]]
        require(script["task"] == row["task"] and script["commit"] == pack["commit"]
                and digest(canonical(sequence)) == script["script_sha256"] == row["script_sha256"],
                "logical script identity mismatch")
        return root, pack, script
    raise ValueError("no matching A manifest at the registered locations")


def blob(root, key):
    require(re.fullmatch("[0-9a-f]{64}", key), "invalid blob reference")
    path = root / "blobs" / key
    require(not path.is_symlink() and not path.parent.is_symlink(), "unexpected symlink")
    data = path.read_bytes()
    require(digest(data) == key, "blob digest mismatch")
    return data


def bundles(registration):
    with (registration / "trace-inputs.csv").open() as stream:
        rows = list(csv.DictReader(stream))
    directory = registration / "replay-evidence/guest-probes/workloads/terminal/native"
    native = {}
    for path in sorted(directory.glob("*.json")):
        source = json.loads(path.read_bytes())
        key = source["script_sha256"]
        require(key not in native, "ambiguous native script")
        native[key] = source["steps"]
    with (directory / "compute-smoke.csv").open() as stream:
        changed = {row["task"] for row in csv.DictReader(stream) if row["algorithm"] == "算法替换"}
    bases = {x["bundle_sha256"]: x for x in rows if x["mode"] == "A"}
    seen = set()
    for line, row in enumerate(rows, 2):
        require(row["mode"] in ("A", "B"), f"line {line}: unknown mode")
        key = row["task"], row["mode"]
        require(key not in seen, f"line {line}: duplicate task/mode")
        seen.add(key)
        base = row if row["mode"] == "A" else bases[row["source_a_sha256"]]
        root, pack, script = read_bundle(base)
        require(all(row[k] == base[k] for k in ("task", "script_sha256", "source")),
                f"line {line}: wrong parent")
        steps = {}
        if row["mode"] == "B":
            steps = native[row["script_sha256"]]
            require(digest(canonical(dict(pack, native_steps=steps))) == row["bundle_sha256"],
                    f"line {line}: reconstructed B digest mismatch")
        rounds = script["rounds"]
        require([r["ordinal"] for r in rounds] == list(range(len(rounds))),
                f"line {line}: discontinuous round sequence")
        for index, step in steps.items():
            turn = rounds[int(index)]
            tools = [op["tool"] for op in turn["operations"] if op["tool"] not in ("declare_delivery", "message")]
            require(str(turn["ordinal"]) == index and step["kind"] in ("compute", "shell")
                    and step["logical_sha256"] == turn["logical_sha256"] and tools == ["exec_command"],
                    f"line {line}: misaligned native step {index}")
        replacement = row["task"] in changed and row["source"] == "reference_solution"
        yield line, row, root, pack, rounds, steps, replacement


def descendants(node):
    yield node
    for child in node.named_children:
        yield from descendants(child)


def word(node):
    raw = node.text.decode()
    try:
        parts = shlex.split(raw)
    except ValueError:
        return raw
    return parts[0] if len(parts) == 1 else raw


def family(name, args):
    """Retain options and operand types, never data literals or source strings."""
    result = []
    for i, value in enumerate(args):
        previous = args[i-1] if i else None
        if previous in ("-c", "-e") and name in PYTHON | INTERPRETERS | {"vim", "nvim"}:
            result.append("<code>")
        elif name in ("echo", "printf") and value not in ("-n", "-e", "-E", "--"):
            result.append("<text>")
        elif name in PYTHON and previous == "-m" and re.fullmatch(r"[\w.]+", value):
            result.append(value)
        elif name in ("make", "pip", "pip3") and i == 0 and re.fullmatch(r"[\w-]+", value):
            result.append(value)
        elif re.fullmatch(r"--?[\w.-]+(?:=.*)?", value):
            result.append(value.split("=", 1)[0])
        elif value == "-":
            result.append("-")
        elif "$" in value or chr(96) in value:
            result.append("<expansion>")
        elif re.fullmatch(r"\d+", value):
            result.append("<number>")
        elif any(char in value for char in ("*", "?")):
            result.append("<pattern>")
        elif len(value) < 512 and PurePosixPath(value).suffix in LANGUAGES:
            result.append("<file" + PurePosixPath(value).suffix + ">")
        else:
            result.append("<arg>")
    return result


class Scan:
    """One virtual workspace per input. Generated scripts are parsed only when reached."""

    def __init__(self, root, pack):
        self.files = {}
        self.cwd = "/app"
        self.stack = set()
        self.calls = []
        for path, key in pack["initial"].items():
            if self.language(path):
                self.files[path] = blob(root, key).decode(errors="replace")

    @staticmethod
    def language(path):
        p = PurePosixPath(path)
        if p.name.lower() in ("makefile", "gnumakefile"):
            return "make"
        return LANGUAGES.get(p.suffix.lower())

    def emit(self, name, args, chain, status="pending"):
        self.calls.append(dict(tool=name, family=args, via=list(chain), status=status))

    def gap(self, reason, chain):
        self.emit("unresolved", [reason], chain, "unknown")

    def resolve(self, path):
        target = os.path.normpath(os.path.join(self.cwd, path))
        if target in self.files:
            return target
        hits = [p for p in self.files if PurePosixPath(p).name == PurePosixPath(path).name]
        return hits[0] if len(hits) == 1 else None

    def follow(self, path, chain, language=None):
        target = self.resolve(path)
        if target is None:
            self.gap("unresolved-script", chain)
            return
        if target in self.stack or len(chain) >= MAX_DEPTH:
            self.gap("cycle-or-depth", chain)
            return
        self.stack.add(target)
        try:
            self.script(language or self.language(target), self.files[target], chain)
        finally:
            self.stack.remove(target)

    def script(self, language, text, chain):
        if len(chain) >= MAX_DEPTH:
            self.gap("script-depth", chain)
        elif language == "bash":
            self.shell(text, chain)
        elif language == "python":
            self.python(text, chain)
        elif language == "make":
            self.make(text, chain)
        elif language == "vim":
            for match in re.finditer(r"(?im)^\s*:?(?:silent!?\s+)?(source|so|execute|exe|!|call\s+system)\s*(.*)", text):
                verb, tail = match.groups()
                if verb in ("source", "so") and re.fullmatch(r"[\w./-]+", tail):
                    self.follow(tail, chain + ("source",), "vim")
                elif verb == "!":
                    self.shell(tail, chain + ("vim-shell",))
                else:
                    self.gap("vim-expression", chain)
        elif language == "sql":
            for line in text.splitlines():
                if line.startswith((".shell ", ".system ")):
                    self.shell(line.split(None, 1)[1], chain + ("sqlite-shell",))
                elif line.startswith(".read "):
                    self.follow(line.split(None, 1)[1], chain + ("sqlite-read",), "sql")
            if re.search(r"(?i)\bload_extension\s*\(", text):
                self.gap("sql-extension", chain)
        elif language in ("scheme", "coq", "fortran"):
            self.emit(language, ["source"], chain)
            if re.search(r"(?i)\b(system|load|execute_command_line)\s", text):
                self.gap("language-loader", chain)
        else:
            self.gap("unknown-interpreter", chain)

    def make(self, text, chain):
        variables = {}
        for line in text.splitlines():
            assignment = re.match(r"^(\w+)\s*[:?]?=\s*(.*)", line)
            if assignment:
                variables[assignment[1]] = assignment[2]
            for snippet in re.findall(r"\$\(shell\s+([^()]*)\)", line):
                self.shell(snippet, chain + ("make-shell",))
            if not line.startswith("\t"):
                continue
            recipe = line.lstrip("\t@-+")
            for _ in range(8):
                expanded = re.sub(r"\$\((\w+)\)|\$\{(\w+)\}",
                                  lambda m: variables.get(m[1] or m[2], m[0]), recipe)
                if expanded == recipe:
                    break
                recipe = expanded
            if re.search(r"\$[({]", recipe):
                self.gap("make-expansion", chain)
            self.shell(recipe, chain + ("recipe",))

    def python(self, text, chain):
        try:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", SyntaxWarning)
                tree = ast.parse(text)
        except (SyntaxError, ValueError):
            self.gap("python-syntax", chain)
            return
        aliases = {}
        for node in ast.walk(tree):
            if isinstance(node, (ast.Import, ast.ImportFrom)):
                for item in node.names:
                    module = node.module if isinstance(node, ast.ImportFrom) else item.name
                    if not module:
                        self.gap("relative-import", chain)
                        continue
                    if item.asname or isinstance(node, ast.ImportFrom):
                        aliases[item.asname or item.name] = (module + "." + item.name
                                                           if isinstance(node, ast.ImportFrom) else module)
                    local = module.replace(".", "/") + ".py"
                    if self.resolve(local):
                        self.follow(local, chain + ("local-import",), "python")
                    else:
                        self.emit("import:" + module, [], chain)
            if not isinstance(node, ast.Call):
                continue
            parts = ast.unparse(node.func).split(".")
            func = aliases.get(parts[0], parts[0]).split(".") + parts[1:]
            name = func[-1]
            if name in ("eval", "exec", "__import__", "import_module"):
                self.gap("dynamic-python", chain)
            if name not in SPAWN or func[0] not in ("subprocess", "os", "asyncio"):
                continue
            if func[0] == "asyncio" and not name.startswith("create_subprocess_"):
                continue
            args = list(node.args)
            if not args:
                args = [kw.value for kw in node.keywords if kw.arg in ("args", "cmd")]
            if not args:
                self.gap("python-subprocess", chain)
                continue
            try:
                value = ast.literal_eval(args[0])
            except (ValueError, TypeError):
                self.gap("python-subprocess", chain)
                continue
            child = chain + ("python:" + name,)
            if isinstance(value, str):
                self.shell(value, child)
            elif isinstance(value, (tuple, list)) and value and all(isinstance(v, str) for v in value):
                self.command(value[0], list(value[1:]), child)
            else:
                self.gap("python-argv", chain)

    def command(self, raw, args, chain, stdin=None):
        if len(chain) >= MAX_DEPTH:
            self.gap("command-depth", chain)
            return
        name = PurePosixPath(raw).name or raw
        if not re.fullmatch(r"[-+.\w:]+", name):
            self.gap("dynamic-command", chain)
            return
        tool = "workspace-script" if "/" in raw and self.language(raw) else name
        self.emit(tool, family(name, args), chain)
        child = chain + (tool,)
        if name == "cd" and args:
            self.cwd = os.path.normpath(os.path.join(self.cwd, args[-1]))
        elif name in PYTHON | INTERPRETERS:
            lang = "python" if name in PYTHON else "bash"
            if "-c" in args and len(args) > args.index("-c") + 1:
                self.script(lang, args[args.index("-c") + 1], child)
            elif "-m" in args and len(args) > args.index("-m") + 1:
                self.emit("import:" + args[args.index("-m") + 1], [], child)
            elif (source := next((s for s in args if not s.startswith("-")), None)):
                self.follow(source, child, lang)
            elif stdin is not None:
                self.script(lang, stdin, child)
            elif "--version" not in args:
                self.gap("interpreter-stdin", child)
        elif name in ("source", ".") and args:
            self.follow(args[0], child, "bash")
        elif name in ("command", "which", "type") and (name != "command" or "-v" in args):
            for target in args:
                if re.fullmatch(r"[\w.+]+", target):
                    self.emit("lookup:" + target, [], child)
        elif name in ("env", "command", "exec", "xargs", "timeout", "nice", "nohup"):
            offset = 1 if name == "timeout" else 0
            index = next((i for i, x in enumerate(args) if i >= offset and not x.startswith("-")
                          and "=" not in x), None)
            if index is None:
                self.gap("wrapper-argv", child)
            else:
                self.command(args[index], args[index+1:], child)
        elif name == "find":
            for i, token in enumerate(args[:-1]):
                if token in ("-exec", "-execdir", "-ok"):
                    self.command(args[i+1], args[i+2:], child)
        elif name == "eval":
            self.gap("shell-eval", child)
        elif name in ("make", "gmake"):
            build = args[args.index("-f")+1] if "-f" in args[:-1] else "Makefile"
            self.follow(build, child, "make")
        elif name == "sed" and "-i" in args and len(args) >= 3:
            target = self.resolve(args[-1])
            if target is not None:
                # Track literal substitutions in generated scripts and build rules.
                change = re.fullmatch(r"s/(\^?)([\w =-]+)/([\w .=-]*)/(g?)", args[-2])
                if change:
                    start, before, after, repeat = change.groups()
                    self.files[target] = "\n".join(
                        line.replace(before, after, -1 if repeat and not start else 1)
                        if not start or line.startswith(before) else line
                        for line in self.files[target].split("\n"))
                else:
                    self.gap("edited-source", child)
        elif name in ("cp", "mv") and len(args) >= 2:
            target = self.resolve(args[-2])
            if target and self.language(args[-1]):
                self.files[os.path.normpath(os.path.join(self.cwd, args[-1]))] = self.files[target]
        elif name in ("pip", "pip3") and args[:1] == ["install"]:
            for package in args[1:]:
                if re.fullmatch(r"[\w.-]+", package):
                    self.emit("install:" + package, [], child)
        elif name in ("vim", "nvim"):
            for i, option in enumerate(args[:-1]):
                if option == "-S":
                    self.follow(args[i+1], child, "vim")
                if option == "-c":
                    self.script("vim", args[i+1], child)
        elif name == "sqlite3":
            self.script("sql", stdin or "\n".join(args[1:]), child)
        elif name == "coqc" and args:
            self.follow(args[-1], child, "coq")
        elif name.startswith(("gfortran", "ifort")):
            self.emit("fortran", ["compile" if "-c" in args else "link"], child)
            for arg in args:
                if self.language(arg) == "fortran":
                    self.follow(arg, child)
        elif "/" in raw and not raw.startswith(("/bin/", "/usr/bin/")):
            self.follow(raw, child)

    def shell(self, text, chain=()):
        if len(chain) >= MAX_DEPTH:
            self.gap("shell-depth", chain)
            return
        tree = SHELL.parse(text.encode()).root_node
        if tree.has_error:
            self.gap("bash-syntax", chain)
        for node in descendants(tree):
            if node.type in {"pipeline", "command_substitution", "process_substitution",
                             "for_statement", "if_statement", "while_statement", "variable_assignment",
                             "test_command", "list", "subshell", "heredoc_redirect", "file_redirect"}:
                self.emit("shell:" + node.type, [c.type for c in node.children if not c.is_named], chain)
            if node.type != "command":
                continue
            current = node.parent
            nested = []
            redirects = []
            while current:
                if current.type in ("pipeline", "command_substitution", "process_substitution", "subshell"):
                    nested.append(current.type)
                if current.type == "redirected_statement":
                    body = current.child_by_field_name("body")
                    commands = [n for n in descendants(body) if n.type == "command"] if body else []
                    if commands and commands[-1] == node:
                        redirects = [r for redir in current.children_by_field_name("redirect")
                                     for r in descendants(redir)]
                    break
                if current.type == "command_substitution":
                    break
                current = current.parent
            name = node.child_by_field_name("name")
            if name is None:
                self.gap("missing-command", chain)
                continue
            args = [word(child) for child in node.children_by_field_name("argument")]
            data = next((r.text.decode() for r in redirects if r.type == "heredoc_body"), None)
            for redir in redirects:
                if redir.type != "file_redirect":
                    continue
                dest = redir.child_by_field_name("destination")
                if dest is None:
                    continue
                filename = word(dest)
                if "<" in redir.text.decode() and self.resolve(filename):
                    data = self.files[self.resolve(filename)]
                if ">" in redir.text.decode() and self.language(filename):
                    target = os.path.normpath(os.path.join(self.cwd, filename))
                    if data is not None and word(name) == "cat":
                        prefix = self.files.get(target, "") if ">>" in redir.text.decode() else ""
                        self.files[target] = prefix + data
                    else:
                        self.gap("generated-file", chain)
            self.command(word(name), args, chain + tuple(reversed(nested)), data)


def inventory(registration):
    return scan_bundles(bundles(registration))


def scan_bundles(entries):
    for line, row, root, pack, rounds, steps, changed in entries:
        scan = Scan(root, pack)
        routes = Counter()
        results = {r["call_id"]: r.get("output") for turn in rounds
                   for r in turn.get("tool_results", []) if "call_id" in r}
        turns = []
        for turn in rounds:
            ordinal = turn["ordinal"]
            step = steps.get(str(ordinal), {})
            operations = []
            for op in turn["operations"]:
                name = op["tool"]
                args = op.get("arguments", {})
                scan.calls = []
                route = "protocol"
                if name == "exec_command":
                    route = "flow" if step.get("kind") == "compute" else "shell"
                    result = results.get(op.get("call_id"))
                    if (isinstance(result, str) and result.startswith("exec_command failed: CreateProcess")
                            and "Rejected(" in result):
                        route = "rejected"
                        scan.emit("printf", ["<rejection>"], ("adapter",))
                    if row["source"] == "recorded":
                        scan.cwd = args.get("workdir") or "/app"
                    files = scan.files.copy() if route == "rejected" else None
                    scan.shell(args["cmd"])
                    if files is not None:
                        scan.files = files
                elif name == "write_file":
                    route = "workspace"
                    if row["source"] == "reference_solution" and pack.get("snapshot_sha256"):
                        route = "shell"
                        scan.emit("printf", ["<data>", ">"], ("adapter",))
                    path = os.path.normpath(os.path.join(scan.cwd, args["path"]))
                    if scan.language(path):
                        scan.files[path] = args["text"]
                elif name == "declare_delivery":
                    route = "workspace"
                elif name in ("write_stdin", "view_image"):
                    route = "shell"
                    scan.emit("python3", ["-B", "session" if name == "write_stdin" else "image"], ("adapter",))
                elif name not in CALLS:
                    route = "unknown"
                    scan.gap("operation", ())
                routes[route] += 1
                action = dict(tool=name, keys=sorted(args), route=route, dependencies=scan.calls)
                if route in ("flow", "rejected"):
                    # The original request is still part of the general porting surface.
                    # Do not attribute its commands to the replacement.
                    action["requested"] = [d for d in scan.calls if d["via"] != ["adapter"]]
                    action["dependencies"] = [d for d in scan.calls if d["via"] == ["adapter"]]
                if route == "flow":
                    action["dependencies"].append(dict(tool="work.run_file", status="flow", via=[],
                                                       family=["io" if "io" in step else "output"]))
                    scan.calls = []
                    scan.python(step["linux_python"], ("comparison-only",))
                    action["linux_comparison"] = scan.calls
                if route == "workspace" and name == "declare_delivery":
                    scan.emit("work.declare_delivery", ["paths"], [], "workspace")
                operations.append(action)
            turns.append(dict(ordinal=ordinal, operations=operations))
        if routes["unknown"]:
            kind = "unknown"
        elif routes["shell"] or routes["rejected"]:
            kind = "mixed" if routes["flow"] else "shell"
        else:
            kind = "flow" if routes["flow"] else "workspace"
        algorithm = changed or any(s.get("algorithm_change") or s.get("algorithm_replacement")
                                   or s.get("classification") in ("algorithm-replacement", "算法替换")
                                   for s in steps.values())
        yield dict(line=line, mode=row["mode"], source=row["source"], kind=kind,
                   bundle_sha256=row["bundle_sha256"], script_sha256=row["script_sha256"],
                   algorithm_change=bool(algorithm and routes["flow"]), routes=routes, turns=turns)


def summarize(items):
    commands = Counter()
    gaps = Counter()
    modes = Counter()
    for item in items:
        modes[item["mode"] + "/" + item["kind"]] += 1
        for turn in item["turns"]:
            for action in turn["operations"]:
                for dep in action["dependencies"]:
                    if dep["status"] == "unknown":
                        gaps[dep["family"][0]] += 1
                    else:
                        commands[dep["tool"]] += 1
    return dict(bundles=modes, rounds=sum(len(i["turns"]) for i in items),
                operations=sum((Counter(i["routes"]) for i in items), Counter()),
                commands=commands, gaps=gaps)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("registration", type=Path)
    parser.add_argument("--out", type=Path, required=True, help="new private report, outside the checkout")
    args = parser.parse_args()
    items = list(inventory(args.registration))
    require(Counter(i["mode"] for i in items) == {"A": 36, "B": 20}, "incomplete registration")
    overview = summarize(items)
    if __file__ != "<stdin>":
        require(not args.out.resolve().is_relative_to(Path(__file__).resolve().parents[2]),
                "keep reports outside the repository")
    with open(args.out, "x", opener=lambda path, flags: os.open(path, flags, 0o600)) as stream:
        json.dump(dict(summary=overview, bundles=items), stream, ensure_ascii=False)
        stream.write("\n")
    print(json.dumps({k: v for k, v in overview.items() if k != "commands"}, sort_keys=True))


if __name__ == "__main__":
    main()
