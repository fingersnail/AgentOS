"""Apply Q327/Q396 to the original checks on the delivered bytes."""

from collections import defaultdict


CANCEL_TIMING = {f"test_tasks_cancel_{when}_max_concurrent" for when in ("below", "at", "above")}


def gateway(rows):
    failures, families = [], defaultdict(set)
    summaries = []
    pairs = defaultdict(dict)
    for row in rows:
        arm = row["arm"]
        checks = row["checks"]
        if len(checks) != 128:
            raise ValueError("128 checker records required for each arm")
        valid = first = 0
        for i, check in enumerate(checks):
            if not check["reference_equal"] or not check["sha256"]:
                failures.append([arm, row["pair"], i, "reference bytes differ"])
            passed = check["first"]["passed"]
            first += int(passed)
            rechecked = (check["recheck"] or {}).get("passed") is True
            valid += int(check["reference_equal"] and (passed or rechecked))
            if not passed:
                keys = check["first"].get("failed_checks", [])
                if check["task"] != "cancel-async-tasks" or not rechecked or not keys:
                    failures.append([arm, row["pair"], i, "unverified first failure"])
                else:
                    for node in keys:
                        test = node.rsplit("::", 1)[-1].split("[", 1)[0]
                        if test in CANCEL_TIMING:
                            families[check["sha256"], "cancel-at-load"].add(arm)
                        elif test in {"test_tasks_run_concurrently", "test_tasks_obey_max_concurrent"}:
                            families[check["sha256"], test].add(arm)
                        else:
                            failures.append([arm, row["pair"], i, "unrecognized timing assertion", node])
        (conflicts,) = row["bins"]["http409"]
        if tuple(conflicts) != (0, 1):
            failures.append([arm, row["pair"], "HTTP 409", conflicts])
        summaries.append(dict(pair=row["pair"], arm=arm, first=first, valid=valid))
        pairs[row["pair"]][arm] = (checks, valid)
    for pair, group in pairs.items():
        a, b = group["A"], group["B"]
        if b[1] < a[1]:
            failures.append([pair, "candidate valid count lower"])
        if any((x["task"], x["sha256"]) != (y["task"], y["sha256"]) for x, y in zip(a[0], b[0], strict=True)):
            failures.append([pair, "different submissions"])
    for key, arms in families.items():
        if arms != {"A", "B"}:
            failures.append([*key, "first-check failure on one arm only"])
    return dict(
        state="未达" if failures else "达标",
        first_checks=summaries,
        defects=failures,
        **{arm: [(r["first"], r["valid"]) for r in summaries if r["arm"] == arm] for arm in "AB"},
        checker_timing=[list(k) for k, arms in families.items() if arms == {"A", "B"}],
        performance_verified=not failures,
    )


def host_after_exit(row):
    timing = row.get("checker_window", {})
    return (timing.get("location") == "host" and timing.get("original") is True
            and 0 < timing.get("guest_exit_ns", 0) <= timing.get("capture_end_ns", 0)
            <= timing.get("grading_start_ns", -1))


def delivery(checks, rows, clock_rules):
    """Compare both deliveries with the frozen reference before attributing a check failure."""
    from q1.clock_fields import RULES
    from q1.terminalbench import COMMIT
    a, b = checks
    if a["task"] != b["task"]:
        return "different-task"
    exact = all(c.get("reference_equal") is True and c.get("sha256")
                and c["sha256"] == c.get("reference_sha256") == a["sha256"] for c in checks)
    if not exact:
        name = a["task"]
        clocks = [c.get("clock") for c in checks]
        if (name in clock_rules and clock_rules[name] == RULES.get(name) and all(clocks)
            and all(c["first"]["passed"] is True and proof["raw_sha256"] == c["sha256"]
                    and proof["masked_sha256"] == proof["reference_masked_sha256"] == clocks[0]["masked_sha256"]
                    for c,proof in zip(checks, clocks))):
            return "clock-only"
        return "different-bytes"
    if all(c["first"]["passed"] is True for c in checks):
        return "identical"
    if a["task"] != "cancel-async-tasks" or not all(map(host_after_exit, rows)):
        return "checker-failure"
    for c in checks:
        if c.get("upstream_commit") != COMMIT:
            return "different-checker"
        for name in ("first", "recheck"):
            attempt = c.get(name)
            if attempt and not attempt["passed"] and not attempt.get("five_second_timeout"):
                return "different-failure"
        if not c["first"]["passed"] and c.get("recheck") is None:
            return "missing-recheck"
    return "checker_timing"


def timing_families(check, attempt):
    """Use exact upstream test nodes except for the registered cancellation family."""
    from q1.terminalbench import COMMIT
    if check.get("upstream_commit") != COMMIT or not attempt or attempt.get("passed") is not False:
        return set()
    families = set()
    for key in attempt.get("failed_checks", ()):
        node = key.split("[", 1)[0]
        if not node:
            return set()
        name = node.rsplit("::", 1)[-1]
        if check["task"] == "cancel-async-tasks" and name in CANCEL_TIMING:
            node = "cancel-at-load"
        families.add(node)
    return families


def rechecked_families(check):
    if check.get("task") != "cancel-async-tasks" or (check.get("recheck") or {}).get("passed") is not True:
        return set()
    families = timing_families(check, check["first"])
    names = {node.rsplit("::", 1)[-1] for node in families}
    return names if names <= {"cancel-at-load", "test_tasks_run_concurrently", "test_tasks_obey_max_concurrent"} else set()


def current_gateway(rows, clock_rules):
    by_pair = defaultdict(dict)
    for row in rows:
        by_pair[row["pair"]][row["arm"]] = row
    failures, counts, timing, clocks = [], [], [], []
    for number, sides in sorted(by_pair.items()):
        pair = [sides[arm] for arm in "AB"]
        if any(len(r["checks"]) != 128 or r["bins"]["http409"] != [[0, 1]] for r in pair):
            failures.append([number, "128 deliveries and zero HTTP 409 required"])
            continue
        for r in pair:
            counts.append(dict(pair=number, arm=r["arm"], first=sum(c["first"]["passed"] for c in r["checks"]),
                               final=sum((c.get("recheck") or c["first"])["passed"] for c in r["checks"])))
        witnesses = defaultdict(set)
        host_witnesses = defaultdict(set)
        after_exit = all(map(host_after_exit, pair))
        for left, right in zip(*(r["checks"] for r in pair), strict=True):
            if left["task"] != right["task"] or not all(c.get("reference_equal") is True and
                    c.get("sha256") == c.get("reference_sha256") == left["sha256"] for c in (left, right)):
                continue
            for arm, check in zip("AB", (left, right)):
                if after_exit:
                    for family in timing_families(check, check["first"]):
                        host_witnesses[check["task"], check["sha256"], family].add(arm)
                for family in rechecked_families(check):
                    witnesses[check["sha256"], family].add(arm)
        for i, checks in enumerate(zip(*(r["checks"] for r in pair), strict=True)):
            status = delivery(checks, pair, clock_rules)
            failed = [c for c in checks if not c["first"]["passed"]]
            if (failed and checks[0]["task"] == checks[1]["task"] and after_exit
                    and all(c.get("reference_equal") is True and c.get("sha256")
                            and c["sha256"] == c.get("reference_sha256") == checks[0]["sha256"] for c in checks)):
                from q1.terminalbench import COMMIT
                if all(c.get("upstream_commit") == COMMIT for c in checks):
                    if all((c.get("recheck") or {}).get("passed") is True for c in failed):
                        status = "Q556"
                    elif all(c.get("recheck") is not None for c in failed):
                        remaining = [c for c in failed if c["recheck"].get("passed") is not True]
                        if all(timing_families(c, c["recheck"])
                               and timing_families(c, c["first"])
                               and all(host_witnesses[c["task"], c["sha256"], family] == {"A", "B"}
                                       for family in timing_families(c, c["first"]) | timing_families(c, c["recheck"]))
                               for c in remaining):
                            status = "Q575"
            if status in ("different-failure", "checker-failure"):
                if failed and all(rechecked_families(c) and all(
                        witnesses[c["sha256"], family] == {"A", "B"} for family in rechecked_families(c))
                        for c in failed):
                    status = "Q396"
            if status in ("checker_timing", "Q396", "Q556", "Q575"):
                timing.append(dict(pair=number, index=i, rule="Q513" if status == "checker_timing" else status,
                                   sha256=checks[0]["sha256"],
                                   attempts=[(c["first"],c.get("recheck")) for c in checks]))
            elif status == "clock-only":
                clocks.append(dict(pair=number, index=i, task=checks[0]["task"],
                                   arms=[c["clock"] for c in checks], rule=clock_rules[checks[0]["task"]]))
            elif status != "identical":
                failures.append([number,i,status])
    return dict(state="未达" if failures else "达标", defects=failures, first_checks=counts,
                checker_timing=timing, clock_only=clocks, performance_verified=not failures)
