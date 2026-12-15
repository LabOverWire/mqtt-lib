import argparse
import collections
import glob
import json
import math
import struct
import sys
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
import hol_excess_decomposition as excess
import loss_groups
import send_holds

TOPICS = 8
CASES = {
    64: "02p_payloadpackets_g*/payloadpackets_router_quic-ptopic_p64_loss1pct_run*",
    256: "02o_holpackets_g*/holpackets_router_quic-ptopic_topics8_holrate500_loss1pct_run*",
    1024: "02p_payloadpackets_g*/payloadpackets_router_quic-ptopic_p1024_loss1pct_run*",
    4096: "02p_payloadpackets_g*/payloadpackets_router_quic-ptopic_p4096_loss1pct_run*",
}
PACKET_OVERHEAD = 26
MESSAGE_OVERHEAD = 72
ROUNDING = 0.13
FULL_PACKETS = (1414, 1420)
CRITERION_MS = excess.NETEM_ONE_WAY_DELAY_US / 2000

Packet = collections.namedtuple("Packet", "time source destination size start")


def read_packets(path):
    data = Path(path).read_bytes()
    (magic,) = struct.unpack("<I", data[:4])
    scale = 1 if magic == send_holds.NANOSECOND_MAGIC else 1000
    packets = []
    position = 24
    while position + 16 <= len(data):
        seconds, fraction, captured, length = struct.unpack(
            "<IIII", data[position : position + 16]
        )
        frame = data[position + 16 : position + 16 + captured]
        position += 16 + captured
        udp = send_holds.ETHERNET_BYTES + (frame[send_holds.ETHERNET_BYTES] & 15) * 4
        source, destination = struct.unpack(">HH", frame[udp : udp + 4])
        packets.append(
            Packet(
                seconds * 1_000_000_000 + fraction * scale,
                source,
                destination,
                length - udp - 8,
                frame[udp + 8 :],
            )
        )
    return packets


def lost_packets(sent, received):
    position = {packet.start: index for index, packet in enumerate(sent)}
    buffers = [
        (position[buffer.start], buffer.size)
        for buffer in received
        if buffer.start in position
    ]
    lost = []
    for (first, size), (following, _) in zip(buffers, buffers[1:]):
        index = first
        covered = 0
        while index < following and covered + sent[index].size <= size:
            covered += sent[index].size
            index += 1
        lost += range(index, following)
    return lost


def topics_in_packet(size, payload):
    messages = (size - PACKET_OVERHEAD) / (payload + MESSAGE_OVERHEAD)
    return max(1, math.ceil(messages - ROUNDING))


def topics_above_median(rows, criterion_ms):
    latencies = collections.defaultdict(list)
    for topic, _, _, latency_us in rows:
        latencies[topic].append(latency_us)
    medians = {topic: float(np.median(v)) for topic, v in latencies.items()}
    bursts = collections.defaultdict(set)
    for topic, sequence, _, latency_us in rows:
        if latency_us - medians[topic] > criterion_ms * 1000:
            bursts[sequence].add(topic)
    return bursts


def single_losses(label):
    router = read_packets(f"{label}_router.pcap")
    broker = collections.Counter(p.source for p in router).most_common(1)[0][0]
    port = collections.Counter(
        p.destination for p in router if p.source == broker
    ).most_common(1)[0][0]
    sent = [p for p in router if p.destination == port]
    received = [
        p
        for p in read_packets(f"{label}_client.pcap")
        if p.source == broker and p.destination == port
    ]
    times = np.array(
        [p.time for p in sent if p.size > send_holds.ACK_ONLY_BYTES], dtype=np.int64
    )
    sequences, published = send_holds.burst_arrivals(f"{label}_messages.csv")
    half_period = int(np.median(np.diff(published))) // 2
    search = min(send_holds.LAG_SEARCH_NS, half_period)
    lag = send_holds.clock_lag(published, times, search)
    arrivals = published + lag - send_holds.LEAD_NS
    by_burst = collections.defaultdict(list)
    for index in lost_packets(sent, received):
        packet = sent[index]
        burst = int(np.searchsorted(arrivals, packet.time, side="right")) - 1
        if packet.size > send_holds.ACK_ONLY_BYTES and burst >= excess.SW:
            by_burst[sequences[burst]].append(packet.size)
    return {seq: sizes[0] for seq, sizes in by_burst.items() if len(sizes) == 1}


def nested(counts):
    return {
        str(key): {str(n): counts[key][n] for n in sorted(counts[key])}
        for key in sorted(counts)
    }


def summarise(results: Path):
    out = {}
    for payload, pattern in CASES.items():
        by_content = collections.defaultdict(collections.Counter)
        by_kind = collections.defaultdict(collections.Counter)
        spiking = collections.defaultdict(collections.Counter)
        labels = sorted(
            path[: -len("_router.pcap")]
            for path in glob.glob(str(results / f"{pattern}_router.pcap"))
        )
        for label in labels:
            rows = loss_groups.read_rows(f"{label}_messages.csv")
            spikes = loss_groups.spiking_topics_by_burst(rows, TOPICS)
            above = topics_above_median(rows, CRITERION_MS)
            for sequence, size in single_losses(label).items():
                delayed = len(above.get(sequence, ()))
                kind = "full" if size in FULL_PACKETS else "partial"
                by_content[topics_in_packet(size, payload)][delayed] += 1
                by_kind[kind][delayed] += 1
                spiking[kind][len(spikes.get(sequence, ()))] += 1
        out[f"{payload} B"] = {
            "runs": len(labels),
            "delayed_by_topics_in_lost_packet": nested(by_content),
            "share_delaying_exactly_those": {
                str(n): by_content[n][n] / sum(by_content[n].values())
                for n in sorted(by_content)
            },
            "delayed_by_packet_kind": nested(by_kind),
            "spiking_by_packet_kind": nested(spiking),
        }
    return out


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, required=True)
    arguments = parser.parse_args()
    json.dump(summarise(arguments.results), sys.stdout, indent=1)
