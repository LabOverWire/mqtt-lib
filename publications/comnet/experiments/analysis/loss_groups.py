import argparse
import collections
import csv
import glob
import json
import sys
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
import hol_excess_decomposition as excess

CASES = {
    "per-topic 256 B": (
        "02j_holref_g*/holref_router_quic-ptopic_qos0_loss1pct_run*",
        8,
    ),
    "per-topic 64 B": (
        "02n_holpayload_g*/holpayload_router_quic-ptopic_p64_loss1pct_run*",
        8,
    ),
    "per-topic 1 KB": (
        "02n_holpayload_g*/holpayload_router_quic-ptopic_p1024_loss1pct_run*",
        8,
    ),
    "per-topic 4 KB": (
        "02n_holpayload_g*/holpayload_router_quic-ptopic_p4096_loss1pct_run*",
        8,
    ),
    "per-publish 125 msg/s": (
        "02k_holsweep_g*/holsweep_router_quic-ppub_topics8_holrate125_loss1pct_run*",
        8,
    ),
    "per-publish 500 msg/s": (
        "02j_holref_g*/holref_router_quic-ppub_qos0_loss1pct_run*",
        8,
    ),
    "per-publish 1000 msg/s": (
        "02k_holsweep_g*/holsweep_router_quic-ppub_topics8_holrate1000_loss1pct_run*",
        8,
    ),
}


def spiking_topics_by_burst(rows, topics):
    per_topic = [[] for _ in range(topics)]
    for topic, seq, receive_ns, latency_us in rows:
        per_topic[topic].append((receive_ns, latency_us, seq))
    bursts = collections.defaultdict(set)
    for topic, messages in enumerate(per_topic):
        messages.sort()
        latency = np.array([m[1] for m in messages], dtype=np.float64)
        if len(latency) <= excess.SW:
            continue
        median = np.median(
            np.lib.stride_tricks.sliding_window_view(latency, excess.SW), axis=1
        )
        for index in range(excess.SW, len(messages)):
            if latency[index] > excess.TH * median[index - excess.SW]:
                bursts[messages[index][2]].add(topic)
    return bursts


def first_bursts(bursts):
    return {seq: topics for seq, topics in bursts.items() if seq - 1 not in bursts}


def group_sizes(bursts):
    return collections.Counter(len(topics) for topics in bursts.values())


def read_rows(path):
    with open(path) as handle:
        return [
            (
                int(r["topic_idx"]),
                int(r["seq"]),
                int(r["receive_ns"]),
                float(r["latency_us"]),
            )
            for r in csv.DictReader(handle)
        ]


def shares(sizes):
    total = sum(sizes.values())
    return {str(size): sizes[size] / total for size in sorted(sizes)}


def summarise(results: Path):
    out = {}
    for name, (pattern, topics) in CASES.items():
        sizes = collections.Counter()
        first_sizes = collections.Counter()
        runs = 0
        for path in sorted(glob.glob(str(results / f"{pattern}_messages.csv"))):
            bursts = spiking_topics_by_burst(read_rows(path), topics)
            sizes += group_sizes(bursts)
            first_sizes += group_sizes(first_bursts(bursts))
            runs += 1
        out[name] = {
            "runs": runs,
            "bursts_with_a_spike": sum(sizes.values()),
            "share_by_topics_delayed": shares(sizes),
            "first_bursts": sum(first_sizes.values()),
            "share_of_first_bursts_by_topics_delayed": shares(first_sizes),
        }
    return out


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, required=True)
    arguments = parser.parse_args()
    json.dump(summarise(arguments.results), sys.stdout, indent=1)
