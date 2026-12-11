"""Verify guest replay telemetry and Linux capacity receipts."""
import re


def disabled(summary):
    sampling = summary.get("guest_memory_sampling")
    recorder = summary.get("mechanism_counts", summary).get("event_measurements_enabled")
    return (recorder is False and summary.get("wait_behavior") == "event-deadline" and isinstance(sampling, dict)
            and sampling.get("enabled") is False and sampling.get("samples") == 0
            and "target_period_ns" in sampling and sampling["target_period_ns"] is None)


def linux_oom(exit_status, vmstat):
    code = exit_status.strip()
    killed = re.search(rb"^oom_kill[ \t]+([0-9]+)[ \t]*$", vmstat, re.MULTILINE)
    return code.isdigit() and 0 < int(code) <= 255 and killed is not None and int(killed[1]) > 0
