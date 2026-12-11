"""Validate cold-path evidence from the workload that generated semantic counters."""
import json

from benchmarks.core import require


def witness(case, serial, nonce):
    if case.name not in ("measurement", "matcher", "irq-locks"):
        return
    prefix = f"m8 witness {nonce} {case.entry} "
    rows = [line[len(prefix):] for line in serial.splitlines() if line.startswith(prefix)]
    require(len(rows) == 1, "语义见证缺失或重复")
    data = json.loads(rows[0])
    require(isinstance(data, dict), "语义见证须为 JSON 对象")
    if case.name == "measurement":
        counts = data["off"]
        require(isinstance(counts, dict) and any(counts.values())
                and all(type(v) is int and v >= 0 for v in counts.values()), "对照缺少执行路径计数")
        for mode in ("on", "lost"):
            require(counts == data[mode], f"测量模式 {mode} 改变了执行路径 {counts} -> {data[mode]}")
    elif case.name == "matcher":
        expected = {"list": [None, True, 7, '引号"和换行\n'], "tag": nonce}
        first, second = data["first"], data["second"]
        require(first == second and json.loads(first) == expected, "同值异序输入在实际 prompt 中的 JSON 表示不稳定")
        cap = data["limit_bytes"]
        require(type(cap) is int and 0 < cap < data["input_bytes"] and data["input_bytes"] >= 65536,
                "没有用超过截断上限的输入")
        require(0 < len(data["bounded"].encode()) <= cap, "实际 prompt 中的大值未按字节截断")
    else:
        registered, linked = data.get("registered"), data.get("linked")
        require(type(registered) is int and type(linked) is int and registered > 0
                and linked == registered, "每个关中断锁都须登记有效的中断处理入口")
