"""M8 scratch-device records, release diagnostics and absolute gates."""
from collections import Counter
import re
from struct import Struct

from benchmarks.core import require
from benchmarks.guest import REGISTRY


HEADER = Struct("<8s16sII")
RECORD = Struct("<IIQQ")
MAGIC = b"M8HIST1\0"
MAX_RECORDS = 1_000_000
WAIT = re.compile(r"^no-switch-wait: (.+) count=([0-9]+)$")


def wait_sites(serial):
    sites = {}
    for line in serial.splitlines():
        if line.startswith("no-switch-wait: ") and line != "no-switch-wait: returned":
            match = WAIT.fullmatch(line)
            require(match is not None, f"损坏的 NoSwitch 诊断 {line}")
            site, count = match.groups()
            sites[site] = sites.get(site, 0) + int(count)
    return sites


def missing_entry(serial, entry):
    lines = serial.splitlines()
    return any(REGISTRY.fullmatch(a) and b == f"unknown scenario: {entry}" for a, b in zip(lines, lines[1:]))


def read_frame(stream, fields, nonce):
    raw = stream.read(HEADER.size)
    require(len(raw) == HEADER.size, "M8 样本头不完整")
    magic, observed, count, rows = HEADER.unpack(raw)
    require(magic == MAGIC and observed == nonce and count == len(fields), "M8 样本头、场次标识或字段数不符")
    require(rows <= MAX_RECORDS, "M8 样本记录超出设备容量")
    records = stream.read(rows * RECORD.size)
    require(len(records) == rows * RECORD.size, "M8 样本记录被截断")
    bins = {field: Counter() for field in fields}
    for field, cpu, value, frequency in RECORD.iter_unpack(records):
        require(field < count and cpu < 8 and frequency > 0, "M8 字段、CPU 或样本频数无效")
        bins[fields[field]][value] += frequency
    return bins, raw + records


CALL_HEADER = Struct("<8s16sI")
CALL = Struct("<QQQQ")
CHUNK_TURN = Struct("<QI")
CHUNK_TURN_WITH_APPEND = Struct("<QIQ")
PARSE_NS = Struct("<Q")


def chunk_turns(stream, nonce, bins, append_by_bytes=None):
    raw = bytearray(stream.read(CALL_HEADER.size))
    require(len(raw) == CALL_HEADER.size, "缺少模型解码轮数据")
    magic, observed, count = CALL_HEADER.unpack(raw)
    require(magic in (b"M8CHUNK\0", b"M8CHUNK2") and observed == nonce and 0 < count <= MAX_RECORDS,
            "解码轮标记或数量错误")
    layout = CHUNK_TURN_WITH_APPEND if magic == b"M8CHUNK2" else CHUNK_TURN
    times = Counter()
    total = 0
    for _ in range(count):
        head = stream.read(layout.size)
        require(len(head) == layout.size, "解码轮头被截断")
        elapsed, n, *append = layout.unpack(head)
        total += n
        require(n > 0 and total <= MAX_RECORDS, "解码轮原始块数无效")
        body = stream.read(n * PARSE_NS.size)
        require(len(body) == n * PARSE_NS.size, "逐块解析耗时被截断")
        parsed = [ns for ns, in PARSE_NS.iter_unpack(body)]
        shared = elapsed - sum(parsed)
        require(shared >= 0, "逐块解析耗时超过解码轮总耗时")
        if append:
            require(0 < append[0] <= shared, "文本追加耗时超出该轮共同开销")
            if append_by_bytes is not None:
                # The guest verifies the contents of each original chunk are exactly one 'x'.
                append_by_bytes.setdefault(n, Counter())[append[0]] += 1
        each, extra = divmod(shared, n)
        times.update(ns + each + (i < extra) for i, ns in enumerate(parsed))
        raw.extend(head)
        raw.extend(body)
    require(times == bins["chunk_cpu_ns"], "逐块 CPU 直方图与解码轮重算不符")
    return raw


def gateway_calls(stream, nonce, bins):
    header = stream.read(CALL_HEADER.size)
    require(len(header) == CALL_HEADER.size, "缺少 D52 完整调用端点")
    magic, observed, count = CALL_HEADER.unpack(header)
    require(magic == b"M8CALLS\0" and observed == nonce and 0 < count <= MAX_RECORDS,
            "D52 调用帧编号或数量无效")
    body = stream.read(count * CALL.size)
    require(len(body) == count * CALL.size, "D52 调用帧被截断")
    net = 0
    for admitted, sent, first_byte, taken in CALL.iter_unpack(body):
        require(0 < admitted <= sent <= first_byte <= taken, "D52 调用端点缺失或顺序错误")
        net += (sent - admitted) + (taken - first_byte)
    mean = (net + count // 2) // count
    require(bins["net_call_ns"] == Counter({mean: 1}), f"D52 net 与本场端点重算结果 {mean} ns 不符")
    return header + body


def stats(values):
    total = sum(values.values())
    if total == 0:
        return {"n": 0}
    out = dict(n=total, min=min(values), max=max(values))
    rank50, rank99 = (total + 1)//2, (99*total + 99)//100
    cumulative = 0
    for value, count in sorted(values.items()):
        cumulative += count
        if cumulative >= rank50 and "p50" not in out:
            out["p50"] = value
        if cumulative >= rank99:
            out["p99"] = value
            break
    return out


def assess_case(case, trials, floors=None):
    """Preserve all attempts and all samples, including those rejected for host interference."""
    groups = {name: {f: Counter() for f in case.fields} for name in ("all", "clean", "disturbed", "unknown")}
    errors, missing = [], []
    classes = Counter(trial['host_class'] for trial in trials if trial.get('host_class'))
    for trial in trials:
        if trial["status"] == "SKIP":
            missing.append(trial["reason"])
            continue
        if trial["status"] == "FAIL":
            errors.append(trial["reason"])
        label = trial["host_class"]
        for field, counts in trial["bins"].items():
            if case.end_to_end and sum(counts.values()) != 1:
                errors.append(f"{field} 每场应有 1 个读数，实际 {sum(counts.values())}")
            groups["all"][field].update(counts)
            groups[label][field].update(counts)
    readings = {label: {field: stats(counts) for field, counts in group.items()} for label, group in groups.items()}
    classified = sum(classes.values())
    result = dict(entry=case.entry, rounds=len(trials), host_classes=dict(classes),
                  disturbed_fraction=classes["disturbed"]/classified if classified else None,
                  readings=readings, reasons=errors)
    if missing and len(missing) == len(trials):
        return dict(result, status="SKIP", reasons=[missing[0]])
    errors.extend(missing)
    minimum = 10 if case.end_to_end else 10_000
    for field, sample in readings["all"].items():
        if sample["n"] < minimum:
            errors.append(f"{field} 样本不足，实际 {sample['n']}，需要 {minimum}")
    for rule in case.rules:
        field = readings["all"][rule.field]
        if not field["n"]:
            continue
        if rule.stat == "each":
            if field["min"] != rule.limit or field["max"] != rule.limit:
                errors.append(f"{rule.field} 应逐次等于 {rule.limit}，实际范围 {field['min']}..{field['max']}")
            continue
        observed, bound = field[rule.stat], rule.limit
        if rule.reference:
            other = readings["all"][rule.reference]
            if not other["n"]:
                continue
            if other[rule.stat] == 0:
                errors.append(f"{rule.reference}.{rule.stat} 分母为零")
                continue
            bound *= other[rule.stat]
        if (rule.op == "<=" and observed > bound) or (rule.op == ">=" and observed < bound):
            errors.append(f"{rule.field}.{rule.stat} 实际 {observed}，要求 {rule.op} {bound}")
        floor = (floors or {}).get(rule.floor)
        if floor is not None and bound < floor:
            errors.append(f"{rule.field} 目标 {bound} ns 低于实测硬件下限 {rule.floor} {floor} ns，需总负责人裁定")
    return dict(result, status="FAIL" if errors else "PASS")
