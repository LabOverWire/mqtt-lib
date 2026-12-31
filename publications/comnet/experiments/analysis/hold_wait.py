import argparse
import collections
import csv
import functools
import glob
import importlib
import json
import os
import re
import sys
from concurrent.futures import ProcessPoolExecutor
from itertools import combinations
from pathlib import Path

import numpy as np
from scipy import ndimage

sys.path.insert(0, str(Path(__file__).parent))
import lost_packets
import send_holds

rerun_numbers = importlib.import_module("rerun_numbers")

CONFIGS = {"TCP": "tcp", **send_holds.CONFIGS}
JITTERS_US = (0, 250, 1000, 4000, 16000)
PATTERN = "02r_holjitter_g*/holjitter_router_{config}_jitter{jitter}_loss1pct_run*"
GROUP = re.compile(r"_g(\d+)$")
FIELDS = ("mean_ms", "median_ms", "hold_ms", "wait_ms", "held_share")
COMPARED = ("mean_ms", "hold_ms", "wait_ms")
MEASURED = (
    "data_packets",
    "lost_data_packets",
    "messages_in_lost_packets",
    "assigned_share",
)
BLOCKED_COUNTERS = ("stream_data_blocked", "data_blocked", "streams_blocked_uni")
ALLOWANCE_NS = 1_000_000
HELD_MS = 1.0
OFFSET_WINDOW = 21
MESSAGE_SHARE = 0.99
CARRIED_SHARE = 0.5
TAIL_NS = 200_000_000


def read_messages(path):
    with open(path) as handle:
        rows = sorted(
            (int(row["publish_ns"]), int(row["latency_us"]))
            for row in csv.DictReader(handle)
        )
    return (
        np.array([published for published, _ in rows], dtype=np.int64),
        np.array([latency for _, latency in rows], dtype=np.float64),
    )


def client_clock_offsets(sent, received):
    arrived = {}
    for buffer in reversed(received):
        arrived[buffer.start] = buffer.time
    matched = [(p.time, arrived[p.start] - p.time) for p in sent if p.start in arrived]
    times = np.array([time for time, _ in matched], dtype=np.int64)
    offsets = np.array([offset for _, offset in matched], dtype=np.int64)
    return times, ndimage.median_filter(offsets, size=OFFSET_WINDOW, mode="nearest")


def on_client_clock(times, known_times, known_offsets):
    return times + np.interp(times, known_times, known_offsets).astype(np.int64)


def first_sends(published, send_times, send_sizes, message_bytes):
    packets = np.full(len(published), -1, dtype=np.int64)
    waiting = collections.deque()
    following = 0
    carried = 0.0
    for packet, (time, size) in enumerate(zip(send_times, send_sizes)):
        while following < len(published) and published[following] <= time:
            waiting.append(following)
            following += 1
        room = size - lost_packets.PACKET_OVERHEAD + carried
        while waiting and room >= CARRIED_SHARE * message_bytes:
            packets[waiting.popleft()] = packet
            room -= message_bytes
        carried = room if waiting else 0.0
    return packets


def after_ack(release, acks):
    previous = np.maximum(
        np.searchsorted(acks, release + send_holds.ACK_SLACK_NS) - 1, 0
    )
    return np.abs(release - acks[previous]) < send_holds.PROMPT_NS


def blocked_events(label):
    total = 0
    for path in glob.glob(f"{label}_broker_quic_*.csv"):
        with open(path) as handle:
            rows = list(csv.DictReader(handle))
        total += sum(
            max((int(row[counter]) for row in rows), default=0)
            for counter in BLOCKED_COUNTERS
        )
    return total


Sends = collections.namedtuple(
    "Sends", "packets typical arrivals payload was_lost measured message_bytes acks"
)


def first_transmissions(label, published, median_us, allowance_ns):
    router = lost_packets.read_packets(f"{label}_router.pcap")
    broker = collections.Counter(p.source for p in router).most_common(1)[0][0]
    port = collections.Counter(
        p.destination for p in router if p.source == broker
    ).most_common(1)[0][0]
    sent = [p for p in router if p.destination == port]
    client = lost_packets.read_packets(f"{label}_client.pcap")
    received = [p for p in client if p.source == broker and p.destination == port]
    acks = np.array(sorted(p.time for p in client if p.source == port), dtype=np.int64)
    lost = set(lost_packets.lost_packets(sent, received))
    data = [
        (index, packet)
        for index, packet in enumerate(sent)
        if packet.size > send_holds.ACK_ONLY_BYTES
    ]
    times = np.array([packet.time for _, packet in data], dtype=np.int64)
    sizes = np.array([packet.size for _, packet in data], dtype=np.int64)
    was_lost = np.array([index in lost for index, _ in data])
    arrivals = on_client_clock(
        times, *client_clock_offsets([packet for _, packet in data], received)
    )
    typical = arrivals - int(median_us * 1000) + allowance_ns
    measured = (typical >= published[0]) & (typical <= published[-1] + TAIL_NS)
    payload = sizes - lost_packets.PACKET_OVERHEAD
    message_bytes = MESSAGE_SHARE * payload[measured & ~was_lost].sum() / len(published)
    packets = first_sends(published, typical, sizes, message_bytes)
    return Sends(
        packets, typical, arrivals, payload, was_lost, measured, message_bytes, acks
    )


def message_holds(sends, published):
    assigned = sends.packets >= 0
    hold = (sends.typical[sends.packets[assigned]] - published[assigned]) / 1e6
    return assigned, hold - np.median(hold)


def split_run(label, published, latency_us, median_us, allowance_ns):
    sends = first_transmissions(label, published, median_us, allowance_ns)
    packets, payload, was_lost, measured = (
        sends.packets,
        sends.payload,
        sends.was_lost,
        sends.measured,
    )
    message_bytes = sends.message_bytes
    assigned, hold = message_holds(sends, published)
    extra = (latency_us[assigned] - median_us) / 1000
    held = hold > HELD_MS
    held_packets = np.unique(packets[assigned][held])
    other_packets = np.setdiff1d(np.unique(packets[assigned][~held]), held_packets)
    prompt = after_ack(sends.arrivals - send_holds.PATH_DELAY_NS, sends.acks)
    return {
        "hold_ms": float(hold.mean()),
        "wait_ms": float(extra.mean() - hold.mean()),
        "held_share": float(held.mean()),
        "assigned_share": float(assigned.mean()),
        "data_packets": int(measured.sum()),
        "lost_data_packets": int((measured & was_lost).sum()),
        "messages_in_lost_packets": float(
            MESSAGE_SHARE * payload[measured & was_lost].sum() / message_bytes
        ),
        "message_bytes": float(message_bytes),
        "held_packets": int(len(held_packets)),
        "held_packets_after_ack": int(prompt[held_packets].sum()),
        "other_packets": int(len(other_packets)),
        "other_packets_after_ack": int(prompt[other_packets].sum()),
        "blocked_events": blocked_events(label),
    }


def group_of(label):
    match = GROUP.search(Path(label).parent.name)
    return f"g{match[1]}" if match else None


def analyse_run(label, allowance_ns=ALLOWANCE_NS):
    published, latency_us = read_messages(f"{label}_messages.csv")
    median_us = float(np.median(latency_us))
    record = {
        "label": Path(label).name,
        "group": group_of(label),
        "messages": int(len(published)),
        "mean_ms": float(latency_us.mean() / 1000),
        "median_ms": median_us / 1000,
    }
    if Path(f"{label}_client.pcap").exists():
        record |= split_run(label, published, latency_us, median_us, allowance_ns)
    return record


def pooled_share(runs, count, total):
    packets = sum(run[total] for run in runs if total in run)
    if not packets:
        return None
    return sum(run[count] for run in runs if total in run) / packets


def field_summary(runs, field):
    values = [run.get(field) for run in runs]
    return rerun_numbers.mean_interval(values) | rerun_numbers.spread(values)


def summarise_case(runs):
    measured = [field for field in MEASURED if any(field in run for run in runs)]
    return (
        {"runs": len(runs)}
        | {field: field_summary(runs, field) for field in (*FIELDS, *measured)}
        | {
            f"{field}_group_median": rerun_numbers.by_group(
                runs, field, lambda values: float(np.median(values))
            )
            for field in FIELDS
        }
        | {
            "held_packets": sum(run.get("held_packets", 0) for run in runs),
            "held_packets_after_ack_share": pooled_share(
                runs, "held_packets_after_ack", "held_packets"
            ),
            "other_packets_after_ack_share": pooled_share(
                runs, "other_packets_after_ack", "other_packets"
            ),
            "runs_with_blocked_events": sum(
                1 for run in runs if run.get("blocked_events")
            ),
        }
    )


def p_values(left, right):
    return {
        field: rerun_numbers.mann_whitney(
            [run.get(field) for run in left], [run.get(field) for run in right]
        )[1]
        for field in COMPARED
    }


def case_labels(results, config, jitter):
    pattern = PATTERN.format(config=config, jitter=jitter)
    return sorted(
        path[: -len("_messages.csv")]
        for path in glob.glob(str(results / f"{pattern}_messages.csv"))
    )


def summarise(results: Path, jobs=1, allowance_ns=ALLOWANCE_NS):
    labels = {
        (name, jitter): case_labels(results, config, jitter)
        for name, config in CONFIGS.items()
        for jitter in JITTERS_US
    }
    every = [label for case in labels.values() for label in case]
    with ProcessPoolExecutor(max_workers=jobs) as pool:
        analyse = functools.partial(analyse_run, allowance_ns=allowance_ns)
        records = dict(zip(every, pool.map(analyse, every)))
    runs = {
        case: [records[label] for label in case_labels]
        for case, case_labels in labels.items()
        if case_labels
    }
    split = [run for case in runs.values() for run in case if "hold_ms" in run]
    return {
        "cases": {
            f"{name} {jitter} us": summarise_case(case)
            for (name, jitter), case in runs.items()
        },
        "smallest_against_largest_jitter": {
            name: p_values(runs[name, JITTERS_US[0]], runs[name, JITTERS_US[-1]])
            for name in CONFIGS
            if (name, JITTERS_US[0]) in runs and (name, JITTERS_US[-1]) in runs
        },
        "between_mappings": {
            f"{jitter} us": {
                f"{left} against {right}": p_values(
                    runs[left, jitter], runs[right, jitter]
                )
                for left, right in combinations(CONFIGS, 2)
                if (left, jitter) in runs and (right, jitter) in runs
            }
            for jitter in JITTERS_US
        },
        "held_packets": sum(run["held_packets"] for run in split),
        "held_packets_after_ack_share": pooled_share(
            split, "held_packets_after_ack", "held_packets"
        ),
        "runs": [run for case in runs.values() for run in case],
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, required=True)
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    parser.add_argument("--allowance-us", type=int, default=ALLOWANCE_NS // 1000)
    arguments = parser.parse_args()
    summary = summarise(
        arguments.results, arguments.jobs, arguments.allowance_us * 1000
    )
    json.dump(summary, sys.stdout, indent=1)
