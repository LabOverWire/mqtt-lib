import argparse
import collections
import csv
import glob
import json
import struct
import sys
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
import hol_excess_decomposition as excess
import loss_groups

TOPICS = 8
RATES = (125, 500, 1000)
CONFIGS = {
    "control-only": "quic-ctl",
    "per-topic": "quic-ptopic",
    "per-publish": "quic-ppub",
}
PATTERN = (
    "02o_holpackets_g*/holpackets_router_{config}_topics8_holrate{rate}_loss1pct_run*"
)
NANOSECOND_MAGIC = 0xA1B23C4D
ETHERNET_BYTES = 14
ACK_ONLY_BYTES = 60
ON_ARRIVAL_NS = 1_500_000
LEAD_NS = 200_000
EARLY_NS = 500_000
LAG_SEARCH_NS = 5_000_000
SENT_SHARE = 0.75
SETTLED_SHARE = 0.25
PATH_DELAY_NS = excess.NETEM_ONE_WAY_DELAY_US * 1000
HOLD_NS = int((excess.TH - 1) * PATH_DELAY_NS)
ACK_SLACK_NS = 500_000
PROMPT_NS = 1_000_000


def read_pcap(path):
    data = Path(path).read_bytes()
    (magic,) = struct.unpack("<I", data[:4])
    scale = 1 if magic == NANOSECOND_MAGIC else 1000
    packets = []
    position = 24
    while position + 16 <= len(data):
        seconds, fraction, captured, _ = struct.unpack(
            "<IIII", data[position : position + 16]
        )
        frame = data[position + 16 : position + 16 + captured]
        position += 16 + captured
        header = ETHERNET_BYTES + (frame[ETHERNET_BYTES] & 15) * 4
        source_port, destination_port, length = struct.unpack(
            ">HHH", frame[header : header + 6]
        )
        packets.append(
            (
                seconds * 1_000_000_000 + fraction * scale,
                source_port,
                destination_port,
                length - 8,
            )
        )
    return packets


def delivery_port(packets, broker_port):
    ports = collections.Counter(
        destination for _, source, destination, _ in packets if source == broker_port
    )
    return ports.most_common(1)[0][0]


def data_sends(packets, port):
    sends = [
        (time, length)
        for time, _, destination, length in packets
        if destination == port and length > ACK_ONLY_BYTES
    ]
    return (
        np.array([time for time, _ in sends], dtype=np.int64),
        np.array([length for _, length in sends], dtype=np.int64),
    )


def clock_lag(arrivals, send_times, search_ns=LAG_SEARCH_NS):
    after = np.searchsorted(send_times, arrivals - search_ns)
    after = after[after < len(send_times)]
    lags = send_times[after] - arrivals[: len(after)]
    return int(np.median(lags[np.abs(lags) <= search_ns]))


def send_holds(arrivals, send_times, send_sizes):
    sent = np.concatenate([[0], np.cumsum(send_sizes)])
    before = np.searchsorted(send_times, arrivals)
    early = np.searchsorted(send_times, arrivals - EARLY_NS)
    burst_bytes = float(
        np.median(
            sent[np.searchsorted(send_times, arrivals + ON_ARRIVAL_NS)] - sent[before]
        )
    )
    settled = SETTLED_SHARE * burst_bytes
    holds = np.zeros(len(arrivals), dtype=np.int64)
    due = float(sent[before[0]])
    for index, arrival in enumerate(arrivals):
        if due - sent[early[index]] < settled:
            due = float(sent[early[index]])
        elif due - sent[before[index]] < settled:
            due = float(sent[before[index]])
        packet = int(np.searchsorted(sent, due + SENT_SHARE * burst_bytes)) - 1
        if packet >= len(send_times):
            holds[index] = send_times[-1] - arrival
        else:
            holds[index] = max(0, send_times[packet] - arrival)
        due += burst_bytes
    return holds, burst_bytes


def burst_arrivals(path):
    published = {}
    with open(path) as handle:
        for row in csv.DictReader(handle):
            sequence = int(row["seq"])
            published[sequence] = max(
                published.get(sequence, 0), int(row["publish_ns"])
            )
    sequences = sorted(published)
    return sequences, np.array([published[s] for s in sequences], dtype=np.int64)


def analyse_run(label):
    sequences, published = burst_arrivals(f"{label}_messages.csv")
    router = read_pcap(f"{label}_router.pcap")
    broker_port = collections.Counter(s for _, s, _, _ in router).most_common(1)[0][0]
    port = delivery_port(router, broker_port)
    send_times, send_sizes = data_sends(router, port)
    lag = clock_lag(published, send_times)
    arrivals = published + lag - LEAD_NS
    holds, burst_bytes = send_holds(arrivals, send_times, send_sizes)
    sent = np.concatenate([[0], np.cumsum(send_sizes)])
    outstanding = (
        sent[np.searchsorted(send_times, arrivals)]
        - sent[np.searchsorted(send_times, arrivals - PATH_DELAY_NS)]
    )
    acks = np.array(
        sorted(
            time
            for time, source, _, _ in read_pcap(f"{label}_client.pcap")
            if source == port
        ),
        dtype=np.int64,
    )
    release = arrivals + holds - lag
    previous_ack = np.searchsorted(acks, release + ACK_SLACK_NS) - 1
    since_ack = release - acks[np.maximum(previous_ack, 0)]
    spikes = loss_groups.spiking_topics_by_burst(
        loss_groups.read_rows(f"{label}_messages.csv"), TOPICS
    )
    delayed = np.array([len(spikes.get(s, ())) for s in sequences])
    return {
        "holds": holds,
        "delayed": delayed,
        "outstanding": outstanding,
        "since_ack": since_ack,
        "burst_bytes": burst_bytes,
    }


def share(mask, of):
    return float(mask[of].mean()) if of.any() else None


def summarise_case(runs, hold_ns=HOLD_NS):
    holds = np.concatenate([r["holds"] for r in runs])
    delayed = np.concatenate([r["delayed"] for r in runs])
    outstanding = np.concatenate([r["outstanding"] for r in runs])
    since_ack = np.concatenate([r["since_ack"] for r in runs])
    held = holds >= hold_ns
    several = delayed >= 2
    return {
        "runs": len(runs),
        "bursts": int(len(holds)),
        "burst_bytes": float(np.median([r["burst_bytes"] for r in runs])),
        "held_share": float(held.mean()),
        "bursts_delaying_one_topic": int((delayed == 1).sum()),
        "held_share_when_one_topic_delayed": share(held, delayed == 1),
        "bursts_delaying_several_topics": int(several.sum()),
        "held_share_when_several_topics_delayed": share(held, several),
        "mean_topics_delayed_when_held": float(delayed[held].mean())
        if held.any()
        else None,
        "mean_topics_delayed_when_sent_on_arrival": float(
            delayed[~held & (delayed > 0)].mean()
        )
        if (~held & (delayed > 0)).any()
        else None,
        "median_bytes_outstanding_when_held": float(np.median(outstanding[held]))
        if held.any()
        else None,
        "median_ms_from_ack_to_release": float(np.median(since_ack[held]) / 1e6)
        if held.any()
        else None,
        "share_released_within_1ms_of_ack": share(np.abs(since_ack) < PROMPT_NS, held),
    }


def summarise(results: Path, hold_ns=HOLD_NS):
    out = {}
    for name, config in CONFIGS.items():
        for rate in RATES:
            pattern = PATTERN.format(config=config, rate=rate)
            labels = sorted(
                path[: -len("_router.pcap")]
                for path in glob.glob(str(results / f"{pattern}_router.pcap"))
            )
            if labels:
                out[f"{name} {rate} msg/s"] = summarise_case(
                    [analyse_run(label) for label in labels], hold_ns
                )
    return out


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, required=True)
    parser.add_argument("--hold-ms", type=float, default=HOLD_NS / 1e6)
    arguments = parser.parse_args()
    json.dump(
        summarise(arguments.results, int(arguments.hold_ms * 1e6)),
        sys.stdout,
        indent=1,
    )
