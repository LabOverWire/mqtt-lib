import argparse
import csv
import glob
import json
import os
import sys
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
import hold_wait
import paper_numbers

BROKERS = {
    "EMQX": ("emqx-control", "emqx-substreams", "emqx-substreams-wildcard"),
    "mqtt5": ("mqtt5-control", "mqtt5-pertopic", "mqtt5-pertopic-wildcard"),
}
LOSSES = (1, 2, 5)
PATTERN = "02s_emqxpackets_g*/emqxpackets_router_{arm}_loss{loss}pct_run*"
TAIL_PERCENTILE = 99


def read_messages(path):
    with open(path) as handle:
        rows = sorted(
            (
                (int(row["publish_ns"]), int(row["latency_us"]), int(row["topic_idx"]))
                for row in csv.DictReader(handle)
            ),
            key=lambda row: row[:2],
        )
    return (
        np.array([published for published, _, _ in rows], dtype=np.int64),
        np.array([latency for _, latency, _ in rows], dtype=np.float64),
        np.array([topic for _, _, topic in rows], dtype=np.int64),
    )


def slowest(latency, topic, percentile=TAIL_PERCENTILE):
    tail = np.zeros(len(latency), dtype=bool)
    for index in np.unique(topic):
        of_topic = topic == index
        tail[of_topic] = latency[of_topic] >= np.percentile(
            latency[of_topic], percentile
        )
    return tail


def tail_hold(hold, latency, topic, percentile=TAIL_PERCENTILE):
    return float(hold[slowest(latency, topic, percentile)].mean())


def analyse_run(label):
    published, latency_us, topic = read_messages(f"{label}_messages.csv")
    sends = hold_wait.first_transmissions(
        label, published, float(np.median(latency_us)), hold_wait.ALLOWANCE_NS
    )
    assigned, hold = hold_wait.message_holds(sends, published)
    return tail_hold(hold, latency_us[assigned], topic[assigned])


def summarise_case(values):
    return {
        "runs": len(values),
        "tail_hold_ms_median": float(np.median(values)),
        "tail_hold_ms_min": float(min(values)),
        "tail_hold_ms_max": float(max(values)),
    }


def summarise(results: Path, jobs=1):
    labels = {
        (arm, loss): sorted(
            path[: -len("_router.pcap")]
            for path in glob.glob(
                str(results / f"{PATTERN.format(arm=arm, loss=loss)}_router.pcap")
            )
        )
        for arms in BROKERS.values()
        for arm in arms
        for loss in LOSSES
    }
    every = [label for case in labels.values() for label in case]
    with ProcessPoolExecutor(max_workers=jobs) as pool:
        records = dict(zip(every, pool.map(analyse_run, every)))
    runs = {
        case: [records[label] for label in case_labels]
        for case, case_labels in labels.items()
        if case_labels
    }
    return {
        "cases": {
            f"{arm} {loss}% loss": summarise_case(values)
            for (arm, loss), values in runs.items()
        },
        "EMQX_against_mqtt5": {
            f"{loss}% loss": {
                f"{left} against {right}": paper_numbers.mann_whitney(
                    runs[left, loss], runs[right, loss]
                )[1]
                for left in BROKERS["EMQX"]
                for right in BROKERS["mqtt5"]
                if (left, loss) in runs and (right, loss) in runs
            }
            for loss in LOSSES
        },
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, required=True)
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    arguments = parser.parse_args()
    json.dump(summarise(arguments.results, arguments.jobs), sys.stdout, indent=1)
