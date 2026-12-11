"""Recorded recover-accuracy-log listing and its two immutable input streams."""
import base64
import hashlib
import inspect
import shlex


TASK = "recover-accuracy-log"
SCRIPT = "22e772c501abe63357ee30e4c72b947011a42bfbed0455e6ec5194adb4b9ee5d"
SNAPSHOT = "2455b18adadb83f8f900f80c222c659ec2e3a778d8c6856aac1ab5a5ba0f5454"
ROUND = "caf1bdbca860d9fb4127bbde1eba3d98ad85ec8b93a86365a354612536d7a450"
COMMAND = ('ls -la /app/raw_logs/ && echo "---GENERATOR---" && cat /app/raw_logs/generator.log'
           ' && echo "---JUDGE---" && cat /app/raw_logs/judge.log')
INPUTS = {
    "/app/raw_logs/generator.log": "22220e0728e4fe43e654d6e2679c14f03acc32dd1ce1f6e0828c0c492de5bc5b",
    "/app/raw_logs/judge.log": "8c6e7ee5b374163047546550bba57026c8c5b32b2bfd6fc18e25ca35c13fbf6d",
}
BODY_SHA = "317f091117132bc34311cbf967ee39bd5c44f0c78a54ccf947c7841eda5363cb"
FULL_SHA = "7e31fe5bcf513927e0811826f94993711672e7851457c6ced919ec57cdd235b4"
PAGE_SHA = "ce56d6182eee227f1502be48c3fb7cec168876cd64b50a7d509903441c810cb3"


def check_listing(output, exit_code, expected):
    """Validate the actual, complete command output before forwarding its first page."""
    import hashlib
    import re

    marker = b"---GENERATOR---\n"
    header, separator, remainder = output.partition(marker)
    if exit_code != 0 or not separator or len(header) + len(marker) >= expected["preview_bytes"]:
        raise ValueError("recorded directory listing did not complete")
    lines = header.decode("ascii").split("\n")
    entries = ((".", "drwx------", None), ("..", "drwxr-xr-x", None),
               ("generator.log", "-rw-------", 2745), ("judge.log", "-rw-------", 2602))
    if len(lines) != 6 or lines[-1] or not re.fullmatch(r"total [0-9]+", lines[0]):
        raise ValueError("unexpected directory listing entries")
    for line, (name, mode, size) in zip(lines[1:5], entries):
        fields = line.split()
        if (len(fields) != 9 or fields[0] != mode or fields[8] != name
                or not fields[1].isdigit() or int(fields[1]) < 1
                or not fields[4].isdigit() or size is not None and int(fields[4]) != size
                or fields[5] not in "Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec".split()
                or not fields[6].isdigit() or not 1 <= int(fields[6]) <= 31
                or not re.fullmatch(r"(?:[01][0-9]|2[0-3]):[0-5][0-9]|[0-9]{4}", fields[7])):
            raise ValueError("wrong directory entry, type, mode or size")
    body = separator + remainder
    def digest(data):
        return hashlib.sha256(data).hexdigest()
    if len(body) != 5375 or digest(body) != expected["listing"]["body_sha256"]:
        raise ValueError("source log bytes or separators differ")
    return dict(exit_code=exit_code, total_bytes=len(output), recorded_total_bytes=expected["total_bytes"],
                preview_bytes=expected["preview_bytes"], preview_sha256=digest(output[:expected["preview_bytes"]]),
                recorded_preview_sha256=expected["preview_sha256"], output_sha256=digest(output),
                recorded_output_sha256=expected["listing"]["recorded_output_sha256"], body_sha256=digest(body))


def registered_listing(task, script_sha, ordinal, index, arguments, preview):
    rule = preview.get("listing", {})
    return (task == TASK and script_sha == SCRIPT and (ordinal, index) == (0, 1)
            and arguments == {"cmd": COMMAND} and preview.get("exit_code") == 0
            and (preview.get("preview_bytes"), preview.get("total_bytes"), preview.get("preview_sha256"))
            == (4096, 5640, PAGE_SHA)
            and (rule.get("snapshot_sha256"), rule.get("body_sha256"), rule.get("recorded_output_sha256"))
            == (SNAPSHOT, BODY_SHA, FULL_SHA))


def register_listing(pack, script, blobs, op, recorded):
    from .recorded_tools import OUTPUT

    if (script["initial"]["snapshot_sha256"] != SNAPSHOT or pack["initial"] != INPUTS
            or script["rounds"][0]["logical_sha256"] != ROUND):
        raise ValueError("recorded log inputs or command changed")
    logs = []
    for path, checksum in INPUTS.items():
        data = (blobs / checksum).read_bytes()
        if hashlib.sha256(data).hexdigest() != checksum:
            raise ValueError(f"registered input changed: {path}")
        logs.append(data)
    body = b"---GENERATOR---\n" + logs[0] + b"---JUDGE---\n" + logs[1]
    raw = recorded[OUTPUT.search(recorded).end():].encode()
    preview = op["shell_preview"]
    preview["listing"] = dict(snapshot_sha256=pack["snapshot_sha256"], body_sha256=hashlib.sha256(body).hexdigest(),
                              recorded_output_sha256=hashlib.sha256(raw).hexdigest(),
                              body_base64=base64.b64encode(body).decode("ascii"))
    if not registered_listing(pack["task"], script["script_sha256"], 0, 1, op["arguments"], preview):
        raise ValueError("unregistered recorded directory listing")
    receipt = check_listing(raw, preview["exit_code"], preview)
    if not raw.endswith(body) or receipt["preview_sha256"] != PAGE_SHA:
        raise ValueError("recorded output disagrees with the immutable input files")


def compact_preview(expected):
    rule = {key: value for key, value in expected["listing"].items() if key != "body_base64"}
    return dict(expected, listing=rule)


def gateway_listing_command(command, expected):
    # The ordinary shell tool exposes only its first page. Validate the real tail inside
    # this command, before returning the unmodified stdout and its actual byte count.
    program = "\n".join(["import subprocess, sys", inspect.getsource(check_listing),
                         "result = subprocess.run(['/bin/bash', '-c', sys.argv[1]], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)",
                         "sys.stdout.buffer.write(result.stdout)", "sys.stdout.buffer.flush()",
                         "if result.returncode: sys.exit(result.returncode if result.returncode > 0 else 128 - result.returncode)",
                         f"check_listing(result.stdout, result.returncode, {compact_preview(expected)!r})"])
    return shlex.join(["/usr/bin/python3", "-B", "-c", program, command])
