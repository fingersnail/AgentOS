"""Translate registered CLI operations shared by the gateway and Linux replay arms."""
import base64
import hashlib
import json
from pathlib import Path
import re
import shlex


RUNNING = re.compile(r"^Process running with session ID (\d+)\s*$", re.M)
EXIT = re.compile(r"^Process exited with code (-?\d+)\s*$", re.M)
OUTPUT = re.compile(r"^(?:Final output|Output):\n", re.M)
PREVIEW_BYTES = 4096
SESSION = Path(__file__).with_name("recorded_session.py")
IMAGE = """import hashlib, json, sys
from pathlib import Path
from PIL import Image
path, expected = sys.argv[1:]
with Path(path).open('rb') as stream:
    digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    stream.seek(0)
    with Image.open(stream) as image:
        image.load()
        receipt = dict(format=image.format, width=image.width, height=image.height, sha256=digest)
print('Q593 ' + json.dumps(receipt))
if digest != expected:
    raise ValueError('observed image differs from the recorded image')
"""


def rejected(output):
    return isinstance(output, str) and output.startswith("exec_command failed: CreateProcess") and "Rejected(" in output


def command(text):
    return dict(tool="exec_command", arguments=dict(cmd=text))


def ordinary_terminal_command(op):
    # Recorded open/poll/interrupt wrappers already enforce the child's registered lifetime.
    return op["tool"] == "exec_command" and op.get("terminal_observation") is True and "adapter_wait_ms" not in op


def shell_deadlines(op, foreground_ms, arm_ms, separate):
    if separate and ordinary_terminal_command(op):
        return foreground_ms, arm_ms
    wait = op.get("job_lifetime_ms", max(foreground_ms, op.get("adapter_wait_ms", 0)))
    lifetime = op.get("job_lifetime_ms", max(wait, 60_000))
    return wait, min(lifetime, arm_ms) if separate else lifetime


def shell_preview(result):
    """Identify a complete recorded stdout/stderr stream longer than the guest's first page."""
    if not isinstance(result, str):
        return None
    marker = OUTPUT.search(result)
    if not marker:
        return None
    exit_code = EXIT.search(result, 0, marker.start())
    if not exit_code:
        return None
    output = result[marker.end():]
    if (re.search(r"(?:…|\.\.\.)\s*\d+ (?:tokens|characters|bytes) truncated", output)
            or (output.startswith("Warning: truncated output (original token count:")
                and re.search(r"…\d+ chars truncated…", output))):
        return None
    data = output.encode()
    if len(data) <= PREVIEW_BYTES:
        return None
    return dict(exit_code=int(exit_code[1]), total_bytes=len(data), preview_bytes=PREVIEW_BYTES,
                preview_sha256=hashlib.sha256(data[:PREVIEW_BYTES]).hexdigest())


class RecordedTools:
    def __init__(self, script, workdir, deliveries=(), job_lifetime_ms=None, *, terminal_images=False, session_launcher=()):
        if job_lifetime_ms is not None and (type(job_lifetime_ms) is not int or job_lifetime_ms < 1):
            raise ValueError("invalid recorded job lifetime")
        self.job_lifetime_ms = job_lifetime_ms
        self.terminal_images = terminal_images
        self.session_launcher = session_launcher
        self.script = script
        self.workdir = workdir
        self.deliveries = deliveries
        self.results = {r["call_id"]: r.get("output") for row in script["rounds"]
                        for r in row.get("tool_results", []) if "call_id" in r}
        operations = [o for row in script["rounds"] for o in row["operations"]]
        self.sessions = {int(o["arguments"]["session_id"]) for o in operations if o["tool"] == "write_stdin"}
        self.interactive = bool(self.sessions)

    def readonly_tail(self, ordinal, index, session):
        # Only a later terminal read of this same process permits an early exit.
        for turn in range(ordinal, len(self.script["rounds"])):
            ops = self.script["rounds"][turn]["operations"]
            for op in ops[index + 1 if turn == ordinal else 0:]:
                args = op.get("arguments", {})
                if args.get("session_id") != int(session):
                    continue
                if op["tool"] != "write_stdin" or args.get("chars", ""):
                    return False
                result = self.results.get(op.get("call_id"))
                header = OUTPUT.split(result, maxsplit=1)[0] if isinstance(result, str) else ""
                if EXIT.search(header):
                    return True
                live = RUNNING.search(header)
                if not live or int(live[1]) != int(session):
                    return False
        return False

    def session(self, action, session, ordinal, index, wait, *args):
        if type(wait) is not int or wait <= 0:
            raise ValueError("invalid recorded foreground wait")
        if action == "open":
            args = (*args, *self.session_launcher)
        values = [action, self.script["script_sha256"], str(session), str(ordinal), str(index), str(wait), self.workdir,
                  str(self.job_lifetime_ms or 0), str(int(self.readonly_tail(ordinal, index, session))), *args]
        program = "import sys\nsys.argv[1:] = " + repr(values) + "\n" + SESSION.read_text()
        end = "Q593_" + hashlib.sha256(program.encode()).hexdigest()
        # The session program and the original shell text can each exceed the
        # guest's single-argument limit. Bash supplies the source over stdin.
        op = command(f"/usr/bin/python3 -B - <<'{end}'\n{program}\n{end}")
        op["adapter_wait_ms"] = wait + 5000
        if self.job_lifetime_ms is not None:
            op["job_lifetime_ms"] = self.job_lifetime_ms
            receipt = dict(action=action, session=int(session), ordinal=ordinal, operation=index, wait_ms=wait,
                           readonly_tail=self.readonly_tail(ordinal, index, session),
                           expected="running" if action == "open" else args[0] if args else None)
            call = self.script["rounds"][ordinal]["operations"][index].get("call_id")
            tape = self.results.get(call)
            payload = OUTPUT.split(tape, maxsplit=1) if isinstance(tape, str) else []
            if len(payload) == 2:
                raw = payload[1].encode()
                receipt.update(original_bytes=len(raw), original_sha256=hashlib.sha256(raw).hexdigest())
            op["recorded_session"] = receipt
            if self.session_launcher:
                op["session_observer_argv"] = values
        return op

    def translate(self, ordinal, index, op):
        original = self.script["rounds"][ordinal]["operations"][index]
        result = self.results.get(original.get("call_id"))
        header = OUTPUT.split(result, maxsplit=1)[0] if isinstance(result, str) else ""
        exit_match = EXIT.search(header)
        running = RUNNING.search(header)
        step = self._translate(ordinal, index, op)
        name = original["tool"]
        terminal = name in ("exec_command", "write_stdin") and exit_match is not None
        # The observing shell exits even when its recorded child must stay live.
        intermediate = running and (name == "write_stdin" or
                                    (name == "exec_command" and int(running[1]) in self.sessions))
        # The image operation returns only after its helper reads and verifies the current file.
        if terminal or intermediate or (name == "view_image" and self.terminal_images):
            return dict(step, terminal_observation=True)
        return step

    def _translate(self, ordinal, index, op):
        original = self.script["rounds"][ordinal]["operations"][index]
        result = self.results.get(original.get("call_id"))
        name = original["tool"]
        args = original.get("arguments", {})
        if name == "exec_command" and self.script.get("task") == "query-optimize":
            from . import recorded_rows
            if self.script["script_sha256"] == recorded_rows.SCRIPT and ordinal in recorded_rows.COMMANDS:
                cmd = op["arguments"]["cmd"]
                if hashlib.sha256(cmd.encode()).hexdigest() != recorded_rows.COMMANDS[ordinal]:
                    raise ValueError("SQL comparison command differs from its registration")
                source = ("import sys\nsys.argv[1:] = " + repr([str(ordinal), cmd]) + "\n" +
                          Path(recorded_rows.__file__).read_text())
                end = "SQL_" + hashlib.sha256(source.encode()).hexdigest()
                op = command(f"/usr/bin/python3 -B - <<'{end}'\n{source}\n{end}")
        if name == "exec_command" and (preview := shell_preview(result)):
            from .recorded_preview import preview_clock
            clock = preview_clock(self.script, ordinal, index, args, self.deliveries,
                                  result[OUTPUT.search(result).end():], preview["preview_bytes"])
            if clock:
                preview["clock"] = clock
            op = dict(op, shell_preview=preview)
        if name == "exec_command" and rejected(result):
            # Only the rejection identity crosses the dispatcher. The denied
            # command is never included in either arm's executable plan.
            receipt = dict(state="rejected_before_spawn", ordinal=ordinal,
                           rejection_sha256=hashlib.sha256(result.encode()).hexdigest())
            return command("printf '%s\\n' " + shlex.quote("Q594 " + json.dumps(receipt, sort_keys=True)))
        if name == "view_image":
            if not isinstance(result, list) or len(result) != 1 or result[0].get("type") != "input_image":
                raise ValueError("recorded view_image has no image observation")
            header, payload = result[0]["image_url"].split(",", 1)
            if header not in ("data:image/png;base64", "data:image/jpeg;base64"):
                raise ValueError("unexpected recorded image format")
            sha = hashlib.sha256(base64.b64decode(payload, validate=True)).hexdigest()
            return command(shlex.join(["/usr/bin/python3", "-B", "-c", IMAGE, args["path"], sha]))
        if name == "write_stdin":
            chars = args.get("chars", "")
            if chars not in ("", "\x03"):
                raise ValueError("input differs from the registered polls and Ctrl-C operations")
            status = OUTPUT.split(result, maxsplit=1)[0] if isinstance(result, str) else ""
            code = EXIT.search(status)
            state = RUNNING.search(status)
            if state and int(state[1]) != args["session_id"]:
                raise ValueError("recorded poll returned a different session")
            expectation = [str(int(code[1]))] if code else (["running"] if state else [])
            return self.session("interrupt" if chars else "poll", args["session_id"], ordinal, index,
                                args["yield_time_ms"], *expectation)
        if name == "exec_command" and isinstance(result, str) and self.interactive:
            match = RUNNING.search(result)
            if match and int(match[1]) in self.sessions:
                if args.get("tty") or args.get("workdir", self.workdir) != self.workdir:
                    raise ValueError("unexpected recorded terminal or working directory")
                return self.session("open", match[1], ordinal, index, args.get("yield_time_ms", 10000), op["arguments"]["cmd"])
            exit_code = EXIT.search(result)
            if exit_code and int(exit_code[1]) != 0:
                # A real unsuccessful exploratory command has a result in the
                # recording. Check the actual exit before the scripted next turn.
                expected = int(exit_code[1])
                return command("(\n" + op["arguments"]["cmd"] + "\n)\nq593_rc=$?\n"
                               + f"printf 'Q593 exit=%d\\n' \"$q593_rc\"\ntest \"$q593_rc\" -eq {expected}")
        if name == "exec_command" and isinstance(result, str) and not self.interactive:
            marker = OUTPUT.search(result)
            code = EXIT.search(result, 0, marker.start() if marker else len(result))
            if code and int(code[1]) != 0:
                expected = int(code[1])
                source = op["arguments"]["cmd"]
                # Linux's CLI expects a successful adapter step. Run the original
                # command unchanged and fail the step if its actual status differs.
                checked = ("(\n" + source + "\n)\nrecorded_rc=$?\n"
                           + f'if [ "$recorded_rc" -ne {expected} ]; then\n'
                           + f'  printf "expected exit {expected}, observed %d\\n" "$recorded_rc" >&2\n  exit 1\nfi')
                return dict(op, arguments=dict(op["arguments"], cmd=checked),
                            recorded_exit=dict(code=expected, command=source))
        return op
