"""M9 first-stage joint acceptance contract, with predeclared endpoints, paired orders and decision rules."""

from dataclasses import asdict, dataclass

from q1.clock_fields import RULES


@dataclass(frozen=True)
class Gate:
    field: str
    statistic: str
    rule: str
    limit: float = 0
    reference: str = ""


@dataclass(frozen=True)
class Case:
    name: str
    driver: str
    image: str
    endpoints: str
    decisions: str
    pairs: int
    samples: int
    gates: tuple


def absolute(field, stat, limit):
    return Gate(field, stat, "absolute", limit)


def noninferior(field):
    return Gate(field, "p99", "Q284")


def observation(field):
    return Gate(field, "median", "observe-Q332-Q284")


MICRO = 10_000
CASES = {
    c.name: c
    for c in (
        Case(
            "agent-call",
            "m8",
            "release",
            "callee dispatch → caller register writeback; median under 10k agents / 64 fanout",
            "M8/D55/Q360/Q365",
            4,
            MICRO,
            (
                absolute("local_ns", "p50", 1000),
                absolute("cross_ns", "p50", 5000),
                absolute("local_ns", "p99", 20000),
                absolute("cross_ns", "p99", 20000),
                Gate("loaded_local_ns", "p50", "ratio", 1.2, "local_ns"),
                Gate("loaded_cross_ns", "p50", "ratio", 1.2, "cross_ns"),
            ),
        ),
        Case(
            "hot-drive",
            "q4",
            "warm",
            "enter → return from scheduled Service::drive on a prebound two-region graph",
            "Q365/Q398",
            4,
            MICRO,
            (Gate("drive_ns", "median", "observe-median"), Gate("drive_ns", "p99", "observe-Q284")),
        ),
        Case(
            "new-binding",
            "q4",
            "paper",
            "fresh caller and callee: environment.stream_call_start → stream_call_ns",
            "Q383",
            4,
            MICRO,
            (absolute("cross_call_ns", "p50", 1000),),
        ),
        *(
            Case(
                "missing-" + reason,
                "q4",
                "warm",
                "environment.missing publication → original calculation finishes after repair",
                "Q383",
                4,
                MICRO,
                (absolute("missing_to_finish_ns", "p50", 150000),),
            )
            for reason in ("command", "dependency", "interface")
        ),
        Case(
            "event-wake",
            "m8",
            "release",
            "matched event publication → recipient awake",
            "M8/Q365",
            4,
            MICRO,
            (absolute("wake_ns", "p50", 1000), noninferior("wake_ns")),
        ),
        Case(
            "step",
            "m8",
            "release",
            "publish 4 KiB dirty page in small region → version visible",
            "M8/Q365/Q390",
            4,
            MICRO,
            (absolute("small_ns", "p50", 10000), noninferior("small_ns")),
        ),
        Case(
            "peer-replay",
            "m8",
            "release",
            "peer projection during actual history replay / peer alone; per-connection order",
            "M8/Q369/Q370/Q377",
            4,
            MICRO,
            (Gate("during_replay_ns", "p99", "ratio", 1.1, "alone_ns"), noninferior("during_replay_ns")),
        ),
        Case(
            "idle-connections",
            "m8",
            "release",
            "one active echo with 1024 idle peers / alone",
            "Q352/Q378",
            4,
            MICRO,
            (
                Gate("with_idle_ns", "p50", "ratio", 1.08, "alone_ns"),
                Gate("with_idle_ns", "p99", "observe-ratio", reference="alone_ns"),
                noninferior("with_idle_ns"),
            ),
        ),
        Case(
            "region-atomic",
            "m8",
            "release",
            "eight cores, shared cache-line add; disjoint-line duration / single-core",
            "M8/Q384/Q389/Q398/Q520",
            4,
            MICRO,
            (noninferior("shared_ns"), noninferior("disjoint_ns"),
             Gate("disjoint_ns", "p50", "ratio", 0.25, "single_ns")),
        ),
        Case("fork", "m8", "release",
             "small guest process fork through exit and wait, with stdout and exit-status checks",
             "Q284/Q475/Q483/Q531/Q539", 4, MICRO, (noninferior("fork_exit_wait_ns"),)),
        Case("model-chunk", "m8", "release", "per-chunk CPU time with zero observers",
             "Q284/Q475/Q483/Q531/Q539", 4, MICRO, (noninferior("chunk_cpu_ns"),)),
        Case("word-call", "m8", "release", "native clock.now transfer samples",
             "M8/Q284/Q540", 4, MICRO, (absolute("call_ns", "p50", 50), noninferior("call_ns"))),
        Case(
            "virtio",
            "m8",
            "release",
            "512 KiB upload request → transfer completion",
            "Q352/Q382/Q386",
            4,
            MICRO,
            (
                absolute("upload_ns", "p50", 2_000_000),
                absolute("upload_ns", "p99", 5_000_000),
                noninferior("upload_ns"),
            ),
        ),
        Case(
            "file-read",
            "m8",
            "release",
            "128 simultaneous cached 4 KiB reads vs single reader, same boot",
            "Q352/Q395",
            4,
            MICRO,
            (Gate("parallel_ns", "p99", "each-ratio", 2.4, "single_ns"),),
        ),
        *(
            Case(
                name,
                "m8",
                "release",
                "spawn QEMU launcher → guest boot: ok"
                + (" (read-only tool volume)" if name.endswith("with-volume") else ""),
                "Q397/Q398",
                10,
                1,
                (observation("host_boot_ns"),),
            )
            for name in ("boot-no-volume", "boot-with-volume")
        ),
        Case("python-first", "python", "python",
             "Q507 first Popen(['python', '-c', 'pass']) through wait, Linux and wAgent guest clocks",
             "Q332/Q507", 10, 1, (Gate("empty_ns", "median", "Q507"),)),
        Case("m8-boot", "m8", "release", "launcher start to boot: ok, stock release",
             "Q332/Q487/Q516/Q525/Q527/Q531", 4, 1, (Gate("host_boot_ns", "median", "Q487"),)),
        Case("harness-tool", "m8", "release", "one local tool turn, gross, model wait and net",
             "Q332/Q487/Q515/Q516/Q520/Q525/Q527", 4, 1, tuple(Gate(f, "median", "Q487") for f in
             ("gross_turn_ns", "model_wait_ns", "net_turn_ns")) + (absolute("net_turn_ns", "median", 2_000_000),)),
        Case(
            "wake-windows",
            "d57",
            "d57",
            "five checkpoints after 1024 groups of real wakes, same boot",
            "D57/Q372/Q374",
            4,
            5,
            (Gate("heap_growth_bytes", "max", "d57", 65536),),
        ),
        Case(
            "gateway128",
            "m8",
            "release",
            "fixed 128 sessions: guest tool-turn interval net of model wait; original checker after timing",
            "M8/Q327/Q332/Q396/Q487/Q489/Q499/Q513/Q516",
            10,
            1,
            (
                absolute("net_call_ns", "median", 20_000_000),
                Gate("net_call_ns", "median", "Q332"),
                Gate("net_call_ns", "median", "Q487-first-four"),
                Gate("first_passed", "median", "gateway-quality"),
            ),
        ),
        *(
            Case(
                f"tasks-{delay}-{size}",
                "e2e",
                "paper",
                f"fixed gateway and all eight Linux configurations, {size} sessions from release to last result",
                "M9/Q354/Q362/Q366/Q368/Q396/Q489/Q499/Q513",
                3,
                1,
                (Gate("wall_ns", "median", "Q366"),),
            )
            for delay in ("none", "uniform")
            for size in (1, 16, 128)
        ),
    )
}
SMOKE = ("agent-call", "virtio", "wake-windows")


# Larger batches accepted by the same-ELF Q284 functional comparison in T0329.
Q4_BATCH = {"missing-interface": 256, "missing-dependency": 256, "hot-drive": 512, "new-binding": 256}


def register(names, smoke, aa_cap):
    cases = []
    for i, name in enumerate(names):
        c = CASES[name]
        count = 1 if smoke else c.pairs
        cases.append(
            {
                **asdict(c),
                **({"known_limitation": "Q540: word-call measures clock.now; linux.ptmx is registered but not exercised."}
                   if name == "word-call" else {}),
                **({"samples_per_boot": Q4_BATCH[name]} if name in Q4_BATCH else {}),
                "protocol": "T0338",
                **({"clock_rules": RULES} if c.driver == "e2e" or name == "gateway128" else {}),
                "smoke": smoke,
                "pairs": count,
                "samples": min(c.samples, 8) if smoke and c.driver != "d57" else c.samples,
                "orders": ["AB" if (j + (1 if name == "python-first" else i)) % 2 == 0 else "BA" for j in range(count)],
                "windows": [[j + 1 for j in range(count)]]
                if smoke
                else [list(range(1, count // 2 + 1)), list(range(count // 2 + 1, count + 1))],
                "seeds": [17] * count,
                "aa_orders": (
                    ["AB", "BA"] * 4
                    if not smoke
                    and aa_cap
                    and any(g.rule in ("Q284", "Q332", "Q487", "Q487-first-four", "observe-Q332-Q284", "observe-Q284") for g in c.gates)
                    else []
                ),
            }
        )
    return cases

# Unique checklist subjects from board/MILESTONES.md. All named measurements in
# each bullet are checked together, including secondary endpoints of one case.
CHECKLIST = {
    "Agent 调用整次": ("agent-call", "hot-drive", "word-call"),
    "新绑定的跨环境调用": ("new-binding", "missing-command", "missing-dependency", "missing-interface"),
    "事件唤醒": ("event-wake", "step"),
    "peer-replay": ("peer-replay",),
    "idle-connections": ("idle-connections", "region-atomic", "fork", "model-chunk"),
    "virtio 上传": ("virtio",),
    "file-read": ("file-read",),
    "来宾启动墙钟": ("boot-no-volume", "boot-with-volume"),
    "空 Python 首次启动": ("python-first",),
    "D57 wake-windows": ("wake-windows",),
    "M8 整场指标": ("m8-boot", "gateway128", "harness-tool"),
    "端到端": tuple(name for name in CASES if name.startswith("tasks-")),
}
