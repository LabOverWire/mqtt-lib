import struct
import sys
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
import send_holds

MS = 1_000_000
PERIOD = 16 * MS
BURST = 2880


def frame(source_port, destination_port, payload):
    ip = bytes([0x45]) + bytes(19)
    udp = struct.pack(">HHHH", source_port, destination_port, payload + 8, 0)
    return bytes(14) + ip + udp


def write_pcap(path, records):
    out = struct.pack("<IHHiIII", send_holds.NANOSECOND_MAGIC, 2, 4, 0, 0, 64, 1)
    for time, source_port, destination_port, payload in records:
        data = frame(source_port, destination_port, payload)
        out += struct.pack(
            "<IIII", time // 10**9, time % 10**9, len(data), payload + 42
        )
        out += data
    path.write_bytes(out)


def test_pcap_records_are_read_back(tmp_path):
    path = tmp_path / "packets.pcap"
    write_pcap(
        path, [(5 * 10**9 + 7, 14567, 40000, 360), (6 * 10**9, 40000, 14567, 36)]
    )
    assert send_holds.read_pcap(path) == [
        (5 * 10**9 + 7, 14567, 40000, 360),
        (6 * 10**9, 40000, 14567, 36),
    ]


def test_delivery_port_is_the_busiest_destination_and_acks_are_dropped():
    packets = [(1, 14567, 40000, 360), (2, 14567, 40000, 36), (3, 14567, 50000, 36)]
    assert send_holds.delivery_port(packets, 14567) == 40000
    times, sizes = send_holds.data_sends(packets, 40000)
    assert times.tolist() == [1] and sizes.tolist() == [360]


def sends(withheld, release):
    times, sizes = [], []
    for burst in range(40):
        when = release if burst in withheld else burst * PERIOD + 300_000
        times += [when] * 8
        sizes += [BURST // 8] * 8
    order = np.argsort(times, kind="stable")
    return np.array(times)[order], np.array(sizes)[order]


def test_bursts_sent_on_arrival_have_no_hold():
    arrivals = np.arange(40) * PERIOD
    holds, burst_bytes = send_holds.send_holds(arrivals, *sends(set(), 0))
    assert burst_bytes == BURST
    assert holds.max() == 300_000


def test_withheld_bursts_are_held_until_release():
    arrivals = np.arange(40) * PERIOD
    release = 12 * PERIOD + 5 * MS
    holds, _ = send_holds.send_holds(arrivals, *sends({10, 11, 12}, release))
    assert holds[10] == release - 10 * PERIOD
    assert holds[11] == release - 11 * PERIOD
    assert holds[12] == release - 12 * PERIOD
    assert holds[9] == 300_000 and holds[13] == 300_000


def test_clock_lag_is_the_median_send_delay():
    arrivals = np.arange(40) * PERIOD
    times, _ = sends(set(), 0)
    assert send_holds.clock_lag(arrivals, times) == 300_000


def test_a_burst_sent_just_before_its_estimated_arrival_is_not_held():
    arrivals = np.arange(40) * PERIOD
    times, sizes = sends(set(), 0)
    times[80:83] = 10 * PERIOD - 100_000
    holds, _ = send_holds.send_holds(arrivals, times, sizes)
    assert holds.max() == 300_000
