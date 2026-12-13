"""Invocation-scoped configuration. Executable resolution precedes insertion of Portal's shims."""
import json
import os
from pathlib import Path


DEFAULT_SESSION_TIMEOUT = 360
SESSION_TIMEOUT_MIN = 0.01
SESSION_TIMEOUT_MAX = 300


def select_deployment(parser, args):
    dsh = "dsh" in args.cli
    if args.scheduler is None:
        args.scheduler = ["off"] if dsh else ["off", "on"]
    if args.interpreter is None:
        args.interpreter = ["default"] if dsh else ["default", "resident"]
    if dsh and not getattr(args, "grade_only", False):
        if not args.task_vm or args.scheduler != ["off"] or args.interpreter != ["default"]:
            parser.error("dsh requires --task-vm --scheduler off --interpreter default")


def options(cli, workspace, stats=None, root=None):
    server = str((root or Path(__file__).resolve().parent) / "stdio.sh")
    args = [str(workspace)]
    if stats:
        args.append(str(Path(stats).resolve(strict=True)))
    if endpoint := os.environ.get("M7_SESSION_SOCKET"):
        server = "/usr/bin/python3"
        args = ["-B", str((root or Path(__file__).resolve().parent) / "bridge.py"), endpoint]
    if cli == "codex":
        config = {"features.shell_tool": False, "features.unified_exec": False,
                  "mcp_servers.session.command": server, "mcp_servers.session.args": args,
                  "mcp_servers.session.tool_timeout_sec": SESSION_TIMEOUT_MAX,
                  "mcp_servers.session.required": True, "mcp_servers.session.default_tools_approval_mode": "approve"}
        return [arg for key, value in config.items() for arg in ("-c", f"{key}={json.dumps(value)}")]
    if cli == "claude":
        mcp = {"mcpServers": {"session": {"command": server, "args": args}}}
        return ["--mcp-config", json.dumps(mcp), "--disallowedTools", "Bash,PowerShell",
                "--allowedTools", "mcp__session__shell,mcp__session__python"]
    raise ValueError(f"unknown client {cli}")
