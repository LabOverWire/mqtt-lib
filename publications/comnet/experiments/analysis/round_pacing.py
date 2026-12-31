import argparse
import collections
import csv
import glob
import json
import os
import sys
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
import lost_packets
import paper_numbers

ARMS = {
    "TCP": "tcp",
    "control-only": "quic-ctl",
    "per-topic": "quic-ptopic",
    "per-publish": "quic-ppub",
}
QUIC_ARMS = tuple(name for name in ARMS if name != "TCP")
CAPTURE_PATTERN = (
    "02t_holgrid_g*/holgrid_router_{arm}_holrate{rate}_p{payload}_loss1pct_run*"
)
CAPTURES = {
    (4096, 31): 100_000_000,
    (1024, 31): 100_000_000,
    (1024, 125): 30_000_000,
}
CLEAN_PATTERN = "02n_holpayload_g*/holpayload_router_{arm}_p{payload}_loss0pct_run*"
CLEAN_PAYLOADS = (1024, 4096)
BROKER_PORT = 14567
DATA_BYTES = 200
GROUP_GAP_NS = 2_000_000
LATE_MS = 29.5
WARMUP_NS = int(paper_numbers.WARMUP_S * 1_000_000_000)

Message = collections.namedtuple("Message", "seq published_ns latency_ms")


def split(times, gap_ns):
    times = np.asarray(times, dtype=np.int64)
    cuts = np.where(np.diff(times) > gap_ns)[0] + 1
    return np.split(times, cuts)


def round_groups(times, round_gap_ns, group_gap_ns=GROUP_GAP_NS):
    return [split(packets, group_gap_ns) for packets in split(times, round_gap_ns)]


def summarise_rounds(rounds):
    gaps = [
        (later[0] - earlier[-1]) / 1e6
        for groups in rounds
        for earlier, later in zip(groups, groups[1:])
    ]
    summary = {
        "rounds": len(rounds),
        "packets_per_round_median": float(
            np.median([sum(len(group) for group in groups) for groups in rounds])
        ),
        "one_group_share": float(np.mean([len(groups) == 1 for groups in rounds])),
        "first_group_packets_median": float(
            np.median([len(groups[0]) for groups in rounds])
        ),
    }
    if gaps:
        summary["gap_between_groups_median_ms"] = float(np.median(gaps))
    return summary


def data_times(packets, to_broker):
    sends = [
        (packet.time, packet.source if to_broker else packet.destination)
        for packet in packets
        if (packet.destination if to_broker else packet.source) == BROKER_PORT
        and packet.size > DATA_BYTES
    ]
    busiest = collections.Counter(port for _, port in sends).most_common(1)[0][0]
    return [time for time, port in sends if port == busiest]


def capture_run(job):
    label, round_gap_ns = job
    publisher = data_times(lost_packets.read_packets(f"{label}_client.pcap"), True)
    broker = data_times(lost_packets.read_packets(f"{label}_router.pcap"), False)
    return (
        round_groups(publisher, round_gap_ns),
        round_groups(broker, round_gap_ns),
    )


def labels(results, pattern, suffix):
    return sorted(
        path[: -len(suffix)] for path in glob.glob(str(results / f"{pattern}{suffix}"))
    )


def captures(results: Path, jobs=1):
    cases = {
        (payload, rate, name): labels(
            results,
            CAPTURE_PATTERN.format(arm=ARMS[name], rate=rate, payload=payload),
            "_client.pcap",
        )
        for payload, rate in CAPTURES
        for name in QUIC_ARMS
    }
    work = [
        (label, CAPTURES[payload, rate])
        for (payload, rate, _), case in cases.items()
        for label in case
    ]
    with ProcessPoolExecutor(max_workers=jobs) as pool:
        records = dict(zip((label for label, _ in work), pool.map(capture_run, work)))
    out = {}
    for (payload, rate, name), case in cases.items():
        if not case:
            continue
        out[f"{payload} B at {rate} msg/s, {name}"] = {
            "runs": len(case),
            "publisher": summarise_rounds(
                [groups for label in case for groups in records[label][0]]
            ),
            "broker": summarise_rounds(
                [groups for label in case for groups in records[label][1]]
            ),
        }
    return out


def read_messages(path):
    with open(path) as handle:
        rows = [
            (int(r["seq"]), int(r["publish_ns"]), int(r["latency_us"]) / 1000)
            for r in csv.DictReader(handle)
        ]
    start = min(published for _, published, _ in rows)
    return [
        Message(seq, published - start, latency) for seq, published, latency in rows
    ]


def measured(messages, warmup_ns=WARMUP_NS):
    return [message for message in messages if message.published_ns >= warmup_ns]


def late(messages, late_ms=LATE_MS):
    return [message for message in messages if message.latency_ms > late_ms]


def late_rounds(messages, late_ms=LATE_MS):
    behind = late(messages, late_ms)
    if not behind:
        return {"last_late_s": None, "rounds": 0, "rounds_with_one_late": 0}
    last = max(message.seq for message in behind)
    per_round = collections.Counter(message.seq for message in behind)
    until_last = {message.seq for message in messages if message.seq <= last}
    return {
        "last_late_s": max(message.published_ns for message in behind) / 1e9,
        "rounds": len(until_last),
        "rounds_with_one_late": sum(per_round[seq] == 1 for seq in until_last),
    }


def summarise_clean(runs, late_ms=LATE_MS):
    messages = [message for run in runs for message in run]
    behind = late(messages, late_ms)
    on_time = np.median(
        [m.latency_ms for m in messages if m.latency_ms <= late_ms] or [np.nan]
    )
    rounds = [late_rounds(run, late_ms) for run in runs]
    last = [r["last_late_s"] for r in rounds if r["last_late_s"] is not None]
    summary = {
        "runs": len(runs),
        "messages": len(messages),
        "late_share": len(behind) / len(messages),
        "runs_with_a_late_message": len(last),
        "rounds_until_last_late": sum(r["rounds"] for r in rounds),
        "rounds_with_one_late": sum(r["rounds_with_one_late"] for r in rounds),
    }
    if behind:
        delays = np.array([m.latency_ms for m in behind]) - on_time
        summary["delay_median_ms"] = float(np.median(delays))
        summary["delay_p10_ms"] = float(np.percentile(delays, 10))
        summary["delay_p90_ms"] = float(np.percentile(delays, 90))
        summary["last_late_s"] = [min(last), max(last)]
    return summary


def clean_link(results: Path):
    out = {}
    for payload in CLEAN_PAYLOADS:
        for name, arm in ARMS.items():
            pattern = CLEAN_PATTERN.format(arm=arm, payload=payload)
            runs = [
                measured(read_messages(f"{label}_messages.csv"))
                for label in labels(results, pattern, "_messages.csv")
            ]
            if runs:
                out[f"{payload} B, {name}"] = summarise_clean(runs)
    return out


def summarise(results: Path, jobs=1):
    return {"captures": captures(results, jobs), "clean_link": clean_link(results)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, required=True)
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    arguments = parser.parse_args()
    json.dump(summarise(arguments.results, arguments.jobs), sys.stdout, indent=1)
