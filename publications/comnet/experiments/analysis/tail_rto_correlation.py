import argparse
import csv
import json
import re
import statistics
import sys
from collections import defaultdict
from pathlib import Path

import numpy as np
from scipy.stats import mannwhitneyu

LABEL = re.compile(
    r"^(?P<tname>.+)_rto(?P<rto>[^_]+)_loss(?P<loss>[0-9.]+)pct_run(?P<run>\d+)$"
)
BROKER_PORT = ":1883"


def mean_topic_p99_ms(json_path):
    try:
        topics = json.loads(json_path.read_text())["results"]["topics"]
    except (OSError, ValueError, KeyError, TypeError):
        return None
    values = [topic["p99_us"] for topic in topics if topic.get("messages", 0) > 0]
    return statistics.fmean(values) / 1000.0 if values else None


def load_messages(path, warmup_s):
    with open(path, newline="") as handle:
        rows = [
            (int(r["publish_ns"]), int(r["receive_ns"]), int(r["latency_us"]))
            for r in csv.DictReader(handle)
        ]
    if not rows:
        return np.empty((0, 3), dtype=np.int64)
    data = np.array(rows, dtype=np.int64)
    start = data[:, 0].min() + int(warmup_s * 1e9)
    return data[data[:, 0] >= start]


def load_sampler(path):
    samples = defaultdict(dict)
    global_counters = {}
    with open(path, newline="") as handle:
        for r in csv.DictReader(handle):
            ts = int(r["timestamp_ns"])
            global_counters[ts] = int(r["tcp_timeouts"] or 0)
            if r["local"].endswith(BROKER_PORT) and r["peer"]:
                samples[r["peer"]][ts] = r
    return samples, global_counters


def subscriber_series(samples):
    if not samples:
        return None
    peer = max(
        samples,
        key=lambda p: max(int(row["bytes_sent"] or 0) for row in samples[p].values()),
    )
    return [samples[peer][ts] for ts in sorted(samples[peer])], peer


def event_intervals(timestamps, flags):
    starts = [timestamps[i - 1] for i in range(1, len(timestamps)) if flags[i]]
    ends = [timestamps[i] for i in range(1, len(timestamps)) if flags[i]]
    return np.array(starts, dtype=np.int64), np.array(ends, dtype=np.int64)


def overlaps(messages, starts, ends, skew_ns):
    if len(ends) == 0 or len(messages) == 0:
        return np.zeros(len(messages), dtype=bool)
    lo = messages[:, 0] - skew_ns
    hi = messages[:, 1] + skew_ns
    idx = np.searchsorted(ends, lo, side="right")
    valid = idx < len(ends)
    hit = np.zeros(len(messages), dtype=bool)
    hit[valid] = starts[idx[valid]] < hi[valid]
    return hit


def analyse_run(label, directory, warmup_s, skew_ms):
    match = LABEL.match(label)
    row = {
        "label": label,
        "transport": match["tname"],
        "rto_min": match["rto"],
        "loss": match["loss"],
        "run": int(match["run"]),
        "mean_topic_p99_ms": mean_topic_p99_ms(directory / f"{label}.json"),
    }
    sampler_path = directory / f"{label}_tcp_info.csv"
    messages_path = directory / f"{label}_messages.csv"
    if not sampler_path.exists() or not messages_path.exists():
        return row
    samples, global_counters = load_sampler(sampler_path)
    series = subscriber_series(samples)
    messages = load_messages(messages_path, warmup_s)
    if series is None or len(messages) == 0:
        return row
    rows, peer = series
    timestamps = [int(r["timestamp_ns"]) for r in rows]
    rto = [float(r["rto_ms"] or 0) for r in rows]
    backoff = [int(r["backoff"] or 0) for r in rows]
    retrans = [int(r["retrans_total"] or 0) for r in rows]
    timeouts = [global_counters.get(ts, 0) for ts in timestamps]
    rto_flags = [False] + [
        timeouts[i] > timeouts[i - 1] or backoff[i] > 0 for i in range(1, len(rows))
    ]
    retx_flags = [False] + [retrans[i] > retrans[i - 1] for i in range(1, len(rows))]
    rto_starts, rto_ends = event_intervals(timestamps, rto_flags)
    retx_starts, retx_ends = event_intervals(timestamps, retx_flags)
    skew_ns = int(skew_ms * 1e6)
    latency_ms = messages[:, 2] / 1000.0
    tail = latency_ms >= np.percentile(latency_ms, 99)
    rest = ~tail
    rto_hit = overlaps(messages, rto_starts, rto_ends, skew_ns)
    retx_hit = overlaps(messages, retx_starts, retx_ends, skew_ns)
    base_ms = float(np.median(latency_ms))
    tail_rate = float(rto_hit[tail].mean())
    rest_rate = float(rto_hit[rest].mean()) if rest.any() else 0.0
    row.update(
        {
            "subscriber_peer": peer,
            "messages": int(len(messages)),
            "tail_messages": int(tail.sum()),
            "median_latency_ms": round(base_ms, 3),
            "rto_ms_median": statistics.median(rto),
            "rto_ms_min": min(rto),
            "rto_events": int(sum(rto_flags)),
            "timeouts_delta": timeouts[-1] - timeouts[0],
            "retrans_delta": retrans[-1] - retrans[0],
            "tail_rto_overlap": round(tail_rate, 4),
            "rest_rto_overlap": round(rest_rate, 4),
            "rto_lift": round(tail_rate / rest_rate, 3) if rest_rate > 0 else None,
            "tail_retx_overlap": round(float(retx_hit[tail].mean()), 4),
            "rest_retx_overlap": round(float(retx_hit[rest].mean()), 4)
            if rest.any()
            else None,
        }
    )
    return row


def summarise(rows):
    groups = defaultdict(list)
    for row in rows:
        if row["mean_topic_p99_ms"] is not None:
            groups[(row["transport"], row["loss"], row["rto_min"])].append(row)
    summary = []
    for (transport, loss, rto_min), members in sorted(groups.items()):
        p99 = [m["mean_topic_p99_ms"] for m in members]
        entry = {
            "transport": transport,
            "loss": loss,
            "rto_min": rto_min,
            "runs": len(members),
            "median_p99_ms": round(statistics.median(p99), 2),
        }
        for key in (
            "rto_ms_median",
            "tail_rto_overlap",
            "rest_rto_overlap",
            "rto_lift",
        ):
            values = [m[key] for m in members if m.get(key) is not None]
            entry[key] = round(statistics.median(values), 4) if values else None
        control = groups.get((transport, loss, "default"))
        if rto_min != "default" and control:
            control_p99 = [m["mean_topic_p99_ms"] for m in control]
            entry["p_vs_default"] = float(
                mannwhitneyu(p99, control_p99, alternative="two-sided").pvalue
            )
        summary.append(entry)
    return summary


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("directory", type=Path)
    parser.add_argument("--warmup-s", type=float, default=5.0)
    parser.add_argument("--skew-ms", type=float, default=20.0)
    parser.add_argument("--runs-csv", type=Path)
    args = parser.parse_args()
    labels = sorted(
        p.name[: -len(".json")]
        for p in args.directory.glob("*.json")
        if LABEL.match(p.stem)
    )
    if not labels:
        print(f"no runs in {args.directory}", file=sys.stderr)
        sys.exit(1)
    rows = [
        analyse_run(label, args.directory, args.warmup_s, args.skew_ms)
        for label in labels
    ]
    if args.runs_csv:
        fields = sorted({key for row in rows for key in row})
        with open(args.runs_csv, "w", newline="") as handle:
            writer = csv.DictWriter(handle, fieldnames=fields, lineterminator="\n")
            writer.writeheader()
            writer.writerows(rows)
    print(json.dumps(summarise(rows), indent=2))


if __name__ == "__main__":
    main()
