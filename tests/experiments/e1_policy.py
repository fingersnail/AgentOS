"""D78 comparison cohorts for the two arms of a registered E1 attempt."""

LEGACY = "legacy-in-flight-16"
CURRENT = "in-flight-128"
PARTIAL = "pending-gateway-128"


def gateway_cohort(width, gateway, admission):
    if int(width) != 128:
        return "registered"
    limit = gateway.get("model_in_flight")
    if limit is None:
        if (admission.get("amendment") == "D78" and admission.get("model_in_flight") == 128
                and admission.get("guest_memory_mib") == 32768 and not gateway.get("capture_finished")):
            return PARTIAL
        return LEGACY
    if limit == 16:
        return LEGACY
    if limit != 128 or gateway.get("guest_memory_mib") != 32768:
        return "different-boot-policy"
    return CURRENT


def cohort(row):
    # The published pre-D78 inventory predates explicit guest policy receipts.
    return row.get("comparison_cohort") or (LEGACY if int(row["width"]) == 128 else "registered")


def restore_boot_cohorts(rows):
    """Apply D83 to pre-D83 CSV rows, using the gateway from the same measured attempt."""
    def attempt(row):
        return row["capture"], row["timing_sha256"], row["bundle_sha256"]

    candidates = [r for r in rows if cohort(r) == "concurrency-unverified" and int(r["width"]) == 128
                  and r.get("capture") and r.get("timing_sha256") and r.get("bundle_sha256")]
    qualified = {attempt(r) for r in candidates if r["side"] == "gateway"
                 and str(r.get("model_in_flight")) == "128" and str(r.get("guest_memory_mib")) == "32768"}
    for row in candidates:
        if attempt(row) in qualified and row["side"] in ("gateway", "linux"):
            row["comparison_cohort"] = CURRENT if str(row.get("guest_memory_mib")) == "32768" else "linux-memory-unverified"
    return bool(qualified)


def comparable(row):
    group = cohort(row)
    return group in ("registered", CURRENT) or (group == PARTIAL and row.get("side") == "linux")
