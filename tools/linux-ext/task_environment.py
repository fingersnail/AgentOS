"""Original task-user filesystem for fixed Terminal-Bench cells in the offline Linux VM."""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess


@contextmanager
def task_systems(root, count, uid, gid, port):
    # Called only by the guest supervisor before it drops to the fixture UID.
    # Preserve the guest firewall and the read-only host 9p export.
    expected = Path("/run/m7-fixed-model-port")
    if not expected.is_file() or expected.read_text().strip() != str(port):
        raise ValueError("the task user requires the isolated fixed-provider VM")
    policy = json.loads(subprocess.check_output(["/usr/bin/nft", "-j", "list", "chain", "inet", "fixture", "out"]))
    if not any(r.get("chain", {}).get("policy") == "drop" for r in policy["nftables"]):
        raise ValueError("missing default-drop guest firewall")
    routes = Path("/proc/net/route").read_text().splitlines()[1:]
    if any(row.split()[1] == "00000000" for row in routes):
        raise ValueError("task VM unexpectedly has a default route")
    mounted = []
    try:
        # Every lane starts from the same read-only guest /usr export.
        lower = os.walk("/usr") if count > 0 else ()
        directories = [Path(parent).relative_to("/usr") for parent, _, _ in lower]
        for n in range(count):
            lane = root / str(n)
            lane.mkdir(parents=True)
            paths = [lane / name for name in ("upper", "work", "usr")]
            for path in paths:
                path.mkdir()
            upper, work, view = paths
            # Directory copy-ups must be writable by the mapped task user.
            for directory in directories:
                dest = upper / directory
                dest.mkdir(exist_ok=True)
                os.chown(dest, uid, gid)
            options = f"lowerdir=/usr,upperdir={upper},workdir={work},index=off"
            subprocess.run(["/busybox", "mount", "-t", "overlay", "overlay", "-o", options, str(view)], check=True)
            mounted.append(view)
        (root / "network.json").write_text(json.dumps(dict(default_route=False, default_policy="drop",
                                                          fixed_provider_port=port)))
        yield
    finally:
        for view in reversed(mounted):
            subprocess.run(["/busybox", "umount", str(view)], check=True)


def apply_profile(args, client, cli, root, lane, *, isolated_shells=False):
    view = root / str(lane) / "usr"
    if not os.path.ismount(view) or not (root / "network.json").is_file():
        raise ValueError("missing the lane's private guest filesystem")
    mount = args.index("--ro-bind")
    if args[mount:mount+3] != ["--ro-bind", "/usr", "/usr"]:
        raise ValueError("unexpected task filesystem layout")
    probe = []
    if isolated_shells:
        from recorded_lane import TASK, TASK_USR
        # The launcher uses the guest's read-only system. The native CLI and
        # each of its sibling shells share the registered writable task system.
        args += ["--bind", str(view), TASK_USR]
        probe = [*TASK, "--"]
    else:
        args[mount:mount+3] = ["--uid", "0", "--gid", "0", "--bind", str(view), "/usr"]
    args.extend(["--setenv", "USER", "root", "--tmpfs", "/etc", "--ro-bind", "/etc/passwd", "/etc/passwd",
                 "--ro-bind", "/etc/group", "/etc/group", "--tmpfs", "/var",
                 "--dir", "/var/lib/dpkg", "--dir", "/var/cache/apt/archives/partial",
                 "--dir", "/var/lib/apt/lists/partial", "--symlink", "usr/bin", "/sbin"])
    if cli == "codex":
        i = client.index("--sandbox")
        client[i+1] = "danger-full-access"
    elif cli == "claude":
        # The declared tool allow-list and non-interactive mode still apply.
        client.extend(["--settings", '{"sandbox":{"enabled":false}}'])
    policy = json.loads((root / "network.json").read_bytes())
    # Observe the IDs in the same namespace and mounts used for the CLI.
    ids = subprocess.check_output([*args, *probe, "/usr/bin/python3", "-c",
                                   "import os; print(os.geteuid(), os.getegid())"], text=True)
    uid, gid = map(int, ids.split())
    if (uid, gid) != (0, 0):
        raise ValueError("the observed task user differs from the registered image user")
    return dict(profile="Q553", outer_uid=os.geteuid(), namespace_uid=uid, namespace_gid=gid,
                cli=cli, network=policy, private_usr=True)
