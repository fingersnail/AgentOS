"""Scope and export the formal E5 Linux waiting-memory measurements."""
import csv
import json
from pathlib import Path


DEPLOYMENT = "linux-kvm-gpusrv62"
WINDOWS = {
    "cli": "each CLI's process trees at simultaneous model wait",
    "guest": "complete guest workload tree from spawn to exit (both CLI workloads)",
    "host": "entire QEMU process from launch to exit, D71 on the assigned host CPUs",
}
FIELDS = ["key", "count", "paired_seed", "deployment", "scope", "window", "cli",
          "status", "reason", "rss_bytes", "pss_bytes", "cpu_ns", "elapsed_ns",
          "external_busy_fraction", "d71_causes"]


def registration(jobs):
    cells = {}
    for experiment, key, arms in jobs:
        if experiment == "E5" and key.startswith("sleep-memory-"):
            commands = dict(arms)
            peer = commands.get("linux-clis", [])
            if "--counts" in peer:
                guest = commands["guest"]
                cells[key] = dict(count=int(peer[peer.index("--counts") + 1]),
                                  paired_seed=int(guest[guest.index("--seed") + 1]))
    return dict(cells=cells, deployment=DEPLOYMENT, windows=WINDOWS,
                units=dict(memory="bytes", cpu="ns", elapsed="ns", external_busy="fraction")) if cells else {}


def rows(key, contract, folder, receipt):
    """Read only the raw files named in the arm's verified evidence manifest."""
    evidence = receipt.get("evidence", {})
    def raw(name):
        return json.loads((folder / name).read_bytes()) if name in evidence else {}

    guest, host, span = raw("guest-tree.json"), raw("load.json"), raw("host-span.json")
    deployment = raw("deployment.json").get("deployment")
    if deployment is not None and deployment != contract["deployment"]:
        raise ValueError(f"{key}: Linux deployment differs from registration")
    cell = contract["cells"][key]
    if guest and (guest["deployment"] != deployment or guest["counts"] != [cell["count"]]):
        raise ValueError(f"{key}: guest deployment or concurrency differs from registration")
    common = dict(key=key, **cell, deployment=contract["deployment"])
    status = receipt.get("status", "missing")
    reasons = []
    if not receipt:
        reasons.append("missing receipt")
    elif status != "complete":
        reasons.append(receipt.get("collector_error") or f"arm {status}, exit {receipt.get('exit_code')}")
    if not deployment:
        reasons.append("deployment unobserved")
    causes = host.get("causes")
    if causes:
        reasons.append("D71 disturbance: " + json.dumps(causes, sort_keys=True))
    if host.get("external_busy_fraction") is None:
        reasons.append("D71 window unavailable")

    observed = {}
    for name in evidence:
        if Path(name).name == "waiting-cli.csv":
            with (folder / name).open(newline="") as stream:
                for record in csv.DictReader(stream):
                    if int(record["size"]) != cell["count"]:
                        continue
                    cli = record["cli"]
                    if cli in observed or cli not in ("codex", "claude") or record["trial"] != "1":
                        raise ValueError(f"{key}: unexpected waiting CLI observation")
                    observed[cli] = record
    for cli in ("codex", "claude"):
        record = observed.get(cli, {})
        reason = record.get("reason") or ("missing waiting sample" if not record else "")
        missing = [field for field in ("rss_bytes", "pss_bytes") if record.get(field) in (None, "")]
        if missing and not reason:
            reason = "unobserved " + ", ".join(missing)
        yield dict(common, scope="cli", window=contract["windows"]["cli"], cli=cli,
                   status=record.get("status", "missing"), reason=" | ".join(filter(None, [*reasons, reason])),
                   rss_bytes=record.get("rss_bytes"), pss_bytes=record.get("pss_bytes"))

    start = span.get("before", {}).get("monotonic_ns")
    end = span.get("after", {}).get("monotonic_ns")
    for scope, metrics in (
        ("guest", dict(rss_bytes=guest.get("peak_tree_rss_bytes"), pss_bytes=guest.get("peak_tree_pss_bytes"),
                       cpu_ns=guest.get("tree_cpu_ns"), elapsed_ns=guest.get("elapsed_ns"))),
        ("host", dict(rss_bytes=host.get("peak_rss_bytes"), pss_bytes=host.get("peak_pss_bytes"),
                      cpu_ns=host.get("qemu_cpu_ns"), elapsed_ns=end-start if None not in (start, end) else None)),
    ):
        absent = [field for field, value in metrics.items() if value is None]
        why = [*reasons, *(["unobserved " + ", ".join(absent)] if absent else [])]
        yield dict(common, scope=scope, window=contract["windows"][scope], status=status,
                   reason=" | ".join(why), **metrics,
                   external_busy_fraction=host.get("external_busy_fraction") if scope == "host" else None,
                   d71_causes=json.dumps(causes) if scope == "host" and causes is not None else None)
