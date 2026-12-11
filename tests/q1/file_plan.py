"""Q354/Q362 fixed logical replies and their executable file-interface adapters."""
import hashlib
import json
from pathlib import Path
import shlex
import subprocess

from benchmarks.core import ROOT


def canonical(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()


def digest(data):
    return hashlib.sha256(data).hexdigest()


def scanner(files, levels, header):
    """Count each literal at most once per LF-delimited line in each bound region."""
    code = [".entry start", "start:"]
    for i, level in enumerate(levels):
        counter = f"r{12+i}"
        code.append(f"mov {counter},0")
        for j, (_, size) in enumerate(files):
            prefix = f"s{i}_{j}_"
            scan, miss, skip, end = [prefix + name for name in ("scan","miss","skip","end")]
            code += ["mov r8,0", scan+":", f"cmp r8,{max(0,size-len(level)+1)}", "jae "+end, "mov r9,r8"]
            for ch in level.encode("ascii"):
                code += [f"movb r10,[upload{j}+r9]", f"cmp r10,{ch}", "jne "+miss, "add r9,1"]
            code += [f"add {counter},1", "mov r8,r9", skip+":", f"cmp r8,{size}", "jae "+end,
                     f"movb r10,[upload{j}+r8]", "add r8,1", "cmp r10,10", "jne "+skip, "jmp "+scan,
                     miss+":", "add r8,1", "jmp "+scan, end+":"]
    def emit(text):
        for ch in text.encode("ascii"):
            code.extend([f"mov r11,{ch}", "movb [work_result+r8],r11", "add r8,1"])
    code.append("mov r8,0")
    emit(header+"\n")
    for i, level in enumerate(levels):
        emit(level+",")
        code += ["mov r15,r8", f"mov r9,r{12+i}", f"digits{i}:", "mov r10,r9", "div r9,10",
                 "mov r11,r9", "imul r11,10", "sub r10,r11", "add r10,48", "movb [work_result+r8],r10",
                 "add r8,1", "cmp r9,0", f"jne digits{i}", "mov r9,r8", "sub r9,1", f"reverse{i}:",
                 "cmp r15,r9", f"jae newline{i}", "movb r10,[work_result+r15]", "movb r11,[work_result+r9]",
                 "movb [work_result+r15],r11", "movb [work_result+r9],r10", "add r15,1", "sub r9,1",
                 f"jmp reverse{i}", f"newline{i}:"]
        emit("\n")
    return "\n".join(code+["ret"])


def file_plans(tasks):
    from functools import lru_cache

    @lru_cache(maxsize=1)
    def templates():
        script = """import * as r from './regex-log.mjs'; import * as a from './cancel-async-tasks.mjs';
          console.log(JSON.stringify({'regex-log':[r.patternText(),r.selfCheck],
            'cancel-async-tasks':[a.sourceText(),a.selfCheck]}));"""
        return json.loads(subprocess.check_output(["node","--input-type=module","-e",script],
                          cwd=ROOT/"tests/guest-probes/workloads/terminal"))

    plans = {}
    for task in tasks:
        if task.name in plans:
            continue
        compute = task.name == "log-summary"
        out = "/app/"+task.output
        # The declaration is used by each exporter to select the committed file.
        # Prepare the pipeline's writable output before its closed Linux command.
        mode = "compute" if compute else "ordinary"
        first = [dict(tool="declare_delivery",mode=mode,outputs=[out])]
        guest = [[["work.declare_delivery",[mode,json.dumps([out],separators=(",",":"))]]]]
        linux = [f"from pathlib import Path\nPath('.declared-output').write_text({task.output!r})"]
        if task.name == "processing-pipeline":
            first.append(dict(tool="write_file",path=out,text=""))
            guest[0].append(["file_write",[out,""]])
            linux[0] += f"\nPath({task.output!r}).write_bytes(b'')"
        logical = [first]
        if compute:
            files = [(p,len(v.encode())) for p,v in sorted(task.files.items()) if p.endswith(".log")]
            levels = ["ERROR","WARNING","INFO"]
            header = "severity,count"
            logical.append([dict(tool="count_lines_to_csv", paths=["/app/"+p for p,_ in files],
                                 match="contains", levels=levels, header=header, line_separator="LF", output=out)])
            guest.append([["work.run_file",["count_levels",scanner(files,levels,header),out,128]]])
            linux.append("from pathlib import Path\n"
                         f"levels = {levels!r}\n"
                         f"lines = [line for path in {[p for p,_ in files]!r} for line in Path(path).read_bytes().split(b'\\n')]\n"
                         "rows = [f'{level},{sum(level.encode() in line for line in lines)}' for level in levels]\n"
                         f"Path({task.output!r}).write_bytes(('\\n'.join([{header!r}] + rows) + '\\n').encode())")
        else:
            if task.name == "processing-pipeline":
                names = list(task.files)
                source = (
                    "import json\nfrom pathlib import Path\n"
                    f"names = {names!r}\n"
                    "for name in names:\n"
                    "    p = Path(name)\n    data = p.read_bytes().replace(b'\\r\\n',b'\\n')\n"
                    "    if name == 'generate_report.sh':\n"
                    "        data = data.replace(b'#!/bin/nonexistent',b'#!/bin/bash',1)\n"
                    "    p.write_bytes(data)\n    p.chmod(0o755)\n"
                    "output = Path('data/output')\noutput.mkdir(parents=True,exist_ok=True)\noutput.chmod(0o755)\n"
                    "files = {n:{'text':Path(n).read_bytes().decode(),'mode':format(Path(n).stat().st_mode & 0o777,'03o')} for n in names}\n"
                    "bundle = dict(files=files,output_dir_mode=format(output.stat().st_mode & 0o777,'03o'))\n"
                    "Path('bundle.json').write_text(json.dumps(bundle,separators=(',',':')))"
                )
            else:
                text, source = templates()[task.name]
                logical.append([dict(tool="write_file",path=out,text=text)])
                guest.append([["file_write",[out,text]]])
                linux.append(f"from pathlib import Path\nPath({task.output!r}).write_bytes({text.encode()!r})")
                source = source.replace("'/app/","'./").replace("'/app'","'.'")
            logical.append([dict(tool="run_python",cwd="/app",source=source)])
            cmd = "cd /app && PYTHONHOME=/usr PYTHONDONTWRITEBYTECODE=1 PYTHONHASHSEED=17 LC_ALL=C TZ=UTC0 exec /usr/bin/python3 -B -S -c " + shlex.quote(source)
            # Match the native foreground wait. A still-running tool fails this fixed turn.
            guest.append([["shell_run",[cmd,30_000,60_000,True]]])
            linux.append(source)
        logical.append("complete")
        plans[task.name] = dict(version="file-interface-v2", task=task.name, rounds=logical,
                                guest=guest, linux=linux, sha256=digest(canonical(logical)),
                                guest_round_sha256=[digest(canonical(turn)) for turn in guest],
                                linux_source_sha256=[digest(code.encode()) for code in linux],
                                logical_bytes=[len(canonical(v)) if v != "complete" else len(b"complete") for v in logical],
                                round_sha256=[digest(canonical(v) if v != "complete" else b"complete") for v in logical],
                                output=task.output, inputs=[dict(path="/app/"+p,bytes=len(v.encode()),region=f"upload{i}")
                                                           for i,(p,v) in enumerate(sorted(task.files.items()))])
    return plans


def audit_sessions(directory, tasks, plans, rows, *, timing_hashes=()):
    from q1.grading import timing_digest

    receipts = [json.loads(s) for s in (directory/"delay.jsonl").read_text().splitlines()]
    provider = [json.loads(s) for s in (directory/"provider.jsonl").read_text().splitlines()]
    if len(provider) != len(receipts) or any(r.get("role") != "worker" for r in provider):
        raise ValueError("v2 requires one actual worker request for each fixed reply")
    calls = {(r["message"], r["sequence"]): r for r in provider}
    if len(calls) != len(provider):
        raise ValueError("duplicate worker request at the same v2 logical round")
    groups = {}
    for r in receipts:
        if r.get("status") != "complete" or not r.get("origin_sha256") or r.get("forwarded_sha256") != r["origin_sha256"]:
            raise ValueError("missing or changed v2 response on the gateway socket")
        groups.setdefault(r["message"],[]).append(r)
    if set(groups) != {r["message"] for r in rows} or len(groups) != len(rows) or len(rows) != len(tasks):
        raise ValueError("v2 session count differs from submitted work")
    audit = []
    for task,row in zip(tasks,rows,strict=True):
        plan = plans[task.name]
        seen = sorted(groups[row["message"]], key=lambda r:r["logical_round"])
        file = row.get("file") or {}
        if not (row.get("reference_equal") and row.get("reply_received") and not row.get("gateway_error")
                and file.get("sha256") == row.get("answer_sha256") and file.get("path") == "app/"+task.output):
            raise ValueError(f"v2 session {row['id']} has missing or mismatched delivery for {task.name}")
        if not row.get("passed") and not (file["sha256"] in timing_hashes and
                timing_digest(Path(row["check_record"])) == file["sha256"]):
            raise ValueError(f"v2 session {row['id']} failed first check for {task.name}")
        if len(seen) != len(plan["rounds"]):
            raise ValueError("v2 fixed round count differs for "+task.name)
        for i,r in enumerate(seen):
            tokens = max(1,(plan["logical_bytes"][i]+3)//4)
            actual = calls.get((row["message"], i))
            tools = [entry[0] for entry in plan["guest"][i]] if i < len(plan["guest"]) else []
            if (not actual or actual["index"] != row["id"] or actual["input"] != file["input"]
                    or actual["worker_plan"] != "file-interface-v2" or actual["tools"] != tools
                    or actual["task"] != task.name or actual["script_sha256"] != plan["sha256"]
                    or actual["logical_sha256"] != plan["round_sha256"][i] or r["session"] != row["id"]):
                raise ValueError(f"v2 session {row['id']} lacks its worker request for logical round {i}")
            if (r["task"],r["logical_round"],r["script_sha256"],r["logical_sha256"],r["logical_tokens"]) != (
                    task.name,i,plan["sha256"],plan["round_sha256"][i],tokens):
                raise ValueError("v2 mismatched logical response for "+task.name)
            target = r["target_ns"][-1]
            if r["mode"] in ("none","uniform") and target != (0 if r["mode"]=="none" else 40_000_000+tokens*5_000_000):
                raise ValueError("v2 mismatched delay for "+task.name)
        audit.append(dict(message=row["message"], task=task.name, calls=len(seen), file=file,
                          script_sha256=plan["sha256"], replies=[r["forwarded_sha256"] for r in seen],
                          targets_ns=[r["target_ns"][-1] for r in seen]))
    return audit


def audit_guest(directory, tasks, plans, rows, *, timing_hashes=()):
    audit = audit_sessions(directory, tasks, plans, rows, timing_hashes=timing_hashes)
    adapter = Path(__file__).with_name("file-decision.mjs")
    return dict(version="file-interface-v2", adapter_sha256=digest(adapter.read_bytes()),
                plan_generator_sha256=digest(Path(__file__).read_bytes()), sessions=audit)
