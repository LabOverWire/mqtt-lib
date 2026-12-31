import argparse
import collections
import glob
import json
import sys
from pathlib import Path

import numpy as np
from scipy import stats

sys.path.insert(0, str(Path(__file__).parent))
import loss_groups
import lost_packets
import send_holds

CAPTURES = (
    "02o_holpackets_g*/holpackets_router_quic-ctl_topics8_holrate125_loss1pct_run*"
)
SWEEP = "02k_holsweep_g*/holsweep_router_quic-ctl_topics8_holrate125_loss1pct_run*"
DELAYED_MS = 40.0
SLOW_MS = 80.0
BURST_SENDS_NS = 10_000_000

Loss = collections.namedtuple("Loss", "burst last_packet")


def single_losses(burst_of_packet, since_arrival, lost, bursts):
    packets = collections.defaultdict(list)
    for burst, since, was_lost in zip(burst_of_packet, since_arrival, lost):
        if 0 <= burst < bursts and since < BURST_SENDS_NS:
            packets[int(burst)].append(bool(was_lost))
    losses = []
    for burst, flags in sorted(packets.items()):
        if sum(flags) == 1:
            losses.append(Loss(burst, flags[-1]))
    return losses


def repair(latency_ms):
    if latency_ms >= SLOW_MS:
        return "slow"
    if latency_ms > DELAYED_MS:
        return "fast"
    return "none"


def longest_latency_ms(rows):
    longest = collections.defaultdict(float)
    for _, sequence, _, latency_us in rows:
        longest[sequence] = max(longest[sequence], latency_us / 1000)
    return longest


def capture_run(label):
    router = lost_packets.read_packets(f"{label}_router.pcap")
    broker = collections.Counter(p.source for p in router).most_common(1)[0][0]
    port = collections.Counter(
        p.destination for p in router if p.source == broker
    ).most_common(1)[0][0]
    sent = [p for p in router if p.destination == port]
    received = [
        p
        for p in lost_packets.read_packets(f"{label}_client.pcap")
        if p.source == broker and p.destination == port
    ]
    missing = set(lost_packets.lost_packets(sent, received))
    data = [
        (index, packet.time)
        for index, packet in enumerate(sent)
        if packet.size > send_holds.ACK_ONLY_BYTES
    ]
    times = np.array([time for _, time in data], dtype=np.int64)
    sequences, published = send_holds.burst_arrivals(f"{label}_messages.csv")
    half_period = int(np.median(np.diff(published))) // 2
    lag = send_holds.clock_lag(
        published, times, min(send_holds.LAG_SEARCH_NS, half_period)
    )
    arrivals = published + lag - send_holds.LEAD_NS
    burst_of_packet = np.searchsorted(arrivals, times, side="right") - 1
    since_arrival = times - arrivals[np.maximum(burst_of_packet, 0)]
    lost = [index in missing for index, _ in data]
    longest = longest_latency_ms(loss_groups.read_rows(f"{label}_messages.csv"))
    return [
        (loss.last_packet, longest[sequences[loss.burst]])
        for loss in single_losses(burst_of_packet, since_arrival, lost, len(sequences))
    ]


def summarise_losses(losses):
    out = {}
    for name, last_packet in (("last_packet", True), ("other_packet", False)):
        latencies = [latency for last, latency in losses if last == last_packet]
        kinds = collections.Counter(repair(latency) for latency in latencies)
        out[name] = {
            "losses": len(latencies),
            "repaired_slow": kinds["slow"],
            "repaired_fast": kinds["fast"],
            "not_delayed": kinds["none"],
            "median_latency_ms": float(np.median(latencies)) if latencies else None,
        }
    return out


def labels(results, pattern, suffix):
    return sorted(
        path[: -len(suffix)] for path in glob.glob(str(results / f"{pattern}{suffix}"))
    )


def captures(results: Path):
    runs = labels(results, CAPTURES, "_router.pcap")
    losses = [loss for label in runs for loss in capture_run(label)]
    return {"runs": len(runs)} | summarise_losses(losses)


def sweep_run(label):
    with open(f"{label}.json") as handle:
        topics = json.load(handle)["results"]["topics"]
    latencies = [
        latency_us / 1000
        for _, _, _, latency_us in loss_groups.read_rows(f"{label}_messages.csv")
    ]
    return {
        "p99_ms": float(np.mean([topic["p99_us"] for topic in topics])) / 1000,
        "slow_share": float(np.mean([latency >= SLOW_MS for latency in latencies])),
    }


def summarise_sweep(runs):
    runs = sorted(runs, key=lambda run: run["slow_share"])
    rho, p_value = stats.spearmanr(
        [run["p99_ms"] for run in runs], [run["slow_share"] for run in runs]
    )
    return {
        "runs": runs,
        "slow_share_min": runs[0]["slow_share"],
        "slow_share_max": runs[-1]["slow_share"],
        "spearman_rho": np.asarray(rho).item(),
        "spearman_p": np.asarray(p_value).item(),
    }


def sweep(results: Path):
    return summarise_sweep(
        [sweep_run(label) for label in labels(results, SWEEP, "_messages.csv")]
    )


def summarise(results: Path):
    return {"captures": captures(results), "sweep": sweep(results)}


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, required=True)
    arguments = parser.parse_args()
    json.dump(summarise(arguments.results), sys.stdout, indent=1)
