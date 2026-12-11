"""Launch receipts and raw waves for the subscription-order ablation."""
import json

CASE = "q2-subscription-order"
ARMS = ("full", "no-wait")


def wave_batch(expected, channel, lost, records, order):
    rows = [row for row in records if row["kind"] in {"subscription-order", "subscription-order-wave", "mechanisms"}]
    batch = dict(expected=expected, channel=channel, lost=lost, rows=rows)
    if order is not None:
        batch["pair_order"] = order
    return batch


def export_waves(points, stage):
    exported = []
    for index, point in enumerate(points):
        saved = dict(point)
        for group in ("warmups", "trials", "retries"):
            if group not in point:
                continue
            saved[group] = []
            for trial in point[group]:
                item = dict(trial)
                batch = item.pop("subscription_waves", None)
                if batch is not None:
                    relative = f'waves/point-{index}-trial-{item["trial"]}-attempt-{item["attempt"]}.json'
                    path = stage / relative
                    path.parent.mkdir(exist_ok=True)
                    path.write_text(json.dumps(batch) + "\n")
                    item["wave_file"] = relative
                saved[group].append(item)
                if point.get("invalid_trial") is trial:
                    saved["invalid_trial"] = item
        exported.append(saved)
    return exported


def valid_pair(on, off, labels=ARMS):
    """Check actual dispatch order before comparing completed boots of one seed."""
    first, second = sorted(zip((on, off), labels, strict=True), key=lambda item: item[0]["pair_order"]["launch"])
    a, b = first[0]["pair_order"], second[0]["pair_order"]
    ordinal = on["trial"]
    arms = list(labels if ordinal < 0 or ordinal % 2 == 0 else reversed(labels))
    return (on["seed"] == off["seed"] and ordinal == off["trial"] == a["ordinal"] == b["ordinal"]
            and [first[1], second[1]] == arms == a["arms"] == b["arms"]
            and (a["position"], b["position"]) == (1, 2) and b["launch"] == a["launch"] + 1
            and a["start_ns"] <= b["start_ns"])
