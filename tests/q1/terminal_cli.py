"""Native tool calls for the four fixed-provider Terminal-Bench scale tasks."""
from contextlib import contextmanager
from io import BytesIO
import json
import os
import shlex
import sys

from benchmarks.core import ROOT
from q1.fixture_provider import stream
from q1.grading import references
from q1.terminalbench import SCRIPTS


def program(task):
    if task.name == "hello-world":
        return """from pathlib import Path
Path('/app/hello.txt').write_text('Hello, world!')"""
    if task.name=="log-summary":
        return """from collections import Counter
from pathlib import Path
counts = Counter(line.split()[2] for path in Path('logs').glob('*.log') for line in path.read_text().splitlines() if line.strip())
Path('summary.csv').write_text('severity,count\\n'+''.join(f'{key},{counts[key]}\\n' for key in ('ERROR','WARNING','INFO')))"""
    if task.name=="processing-pipeline":
        return f"""import json
from pathlib import Path
files = {{}}
for name in {SCRIPTS!r}:
    path = Path(name)
    text = path.read_text().replace('#!/bin/nonexistent','#!/bin/bash',1)
    path.write_text(text)
    path.chmod(0o755)
    files[name] = dict(text=text,mode='755')
Path('bundle.json').write_text(json.dumps(dict(files=files,output_dir_mode='755'),separators=(',',':')))"""
    # These tasks submit a regex or a Python function as their complete output.
    return f"from pathlib import Path\nPath({task.output!r}).write_text({references()[task.name]['text']!r})"


class FixedTools:
    model, temperature, key = "terminal-fixed",0.0,""

    def __init__(self, task):
        self.task = task
        self.turn = 0

    @contextmanager
    def response(self, route, body, query):
        # Share the native event and tool schemas with the Linux deployment.
        ext = str(ROOT/"tools/linux-ext")
        if ext not in sys.path:
            sys.path.insert(0,ext)
        from replay import catalog, events, logical_call
        tool = None
        logical = None
        if self.turn==0:
            code = program(self.task)
            logical = logical_call("python", [code])
            persistent = os.environ.get("M7_INTERPRETER_MODE")=="on"
            for ns,name,schema in catalog(body.get("tools",[])):
                if persistent and "session" in f"{ns}.{name}".lower() and name.lower().endswith("python"):
                    tool = (ns,name,{"code":code})
                    break
                if not persistent and name in ("Bash","shell","shell_command","exec_command"):
                    cmd = "python3 -c "+shlex.quote(code)
                    props = schema.get("properties",{})
                    args = ({"cmd":cmd} if "cmd" in props else
                            {"command":["/bin/sh","-c",cmd]} if props.get("command",{}).get("type")=="array" else {"command":cmd})
                    tool = (ns,name,args)
                    break
            if not tool:
                raise ValueError("native client has no requested execution tool")
        elif self.turn!=1:
            raise ValueError("unexpected extra turn after fixed tool completion")
        msg, frames = events(route,self.turn,tool,"complete",logical)
        self.turn += 1
        streaming = body.get("stream",False)
        wire = stream(frames,True) if streaming else json.dumps(msg)
        with BytesIO(wire.encode()) as incoming:
            incoming.status = 200
            incoming.getheader = lambda *args: "text/event-stream" if streaming else "application/json"
            yield incoming
