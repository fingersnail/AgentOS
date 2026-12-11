"""Formal timing CPU groups and the registered E1 subgroups for each lane count."""

GROUPS = {"0-7": list(range(8)), "10-17": list(range(10, 18))}
E1_CPU_GROUPS = {
    1: ("0-1", "2-3", "4-5", "6-7", "10-11", "12-13", "14-15", "16-17"),
    16: ("0-3", "4-7", "10-13", "14-17"),
    128: ("10-17",),
}
TERMINAL_GROUPS = dict(GROUPS)
for labels in E1_CPU_GROUPS.values():
    for label in labels:
        first, last = map(int, label.split("-"))
        TERMINAL_GROUPS[label] = list(range(first, last + 1))


def measured_group(window, width):
    group = window.get("cpu_group")
    cpus = window.get("timing_cpus")
    if group:
        if group not in E1_CPU_GROUPS[int(width)] or (cpus is not None and sorted(cpus) != TERMINAL_GROUPS[group]):
            raise ValueError(f"D77 CPU group {group} differs from the {width}-lane timing receipt {cpus}")
        return group
    if cpus:
        observed = sorted(cpus)
        return next((name for name, members in TERMINAL_GROUPS.items() if observed == members), ",".join(map(str, observed)))
    return None
