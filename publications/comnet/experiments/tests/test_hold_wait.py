import struct
import sys
from pathlib import Path

import numpy as np
import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
import hold_wait
import lost_packets
import send_holds

MS = 1_000_000
PERIOD = 16 * MS
BROKER = 14567
SUBSCRIBER = 40000
PACKET = 356
MESSAGE = PACKET - lost_packets.PACKET_OVERHEAD
TOPICS = 8
BURSTS = 200
PATH = 25 * MS
TO_ROUTER = 400_000
TYPICAL_US = 25_500
HELD_BURST = 50
HELD_BY = 9_400_000
LOST_BURST = 100
RESENT_AFTER = 30 * MS
CLOCK_STEP = 3 * MS
CLOCK_DRIFT = 20_000


def write_pcap(path, records):
    out = struct.pack("<IHHiIII", send_holds.NANOSECOND_MAGIC, 2, 4, 0, 0, 64, 1)
    for time, source, destination, size, identity in records:
        udp = struct.pack(">HHHH", source, destination, size + 8, 0)
        data = bytes(14) + bytes([0x45]) + bytes(19) + udp + struct.pack(">Q", identity)
        out += struct.pack("<IIII", time // 10**9, time % 10**9, len(data), size + 42)
        out += data
    path.write_bytes(out)


def router_clock(time):
    return time + CLOCK_STEP + CLOCK_DRIFT * time // 10**9


def write_run(directory, fastest_lead_us=0):
    directory.mkdir(parents=True)
    label = directory / "holjitter_router_quic-ppub_jitter0_loss1pct_run1"
    messages, router, client = [], [], []
    identity = 0
    for burst in range(BURSTS):
        for topic in range(TOPICS):
            published = 10**9 + burst * PERIOD + topic * 1000
            held = HELD_BY if burst == HELD_BURST and topic >= 4 else 0
            lost = burst == LOST_BURST and topic == 2
            lead = fastest_lead_us * 1000 if topic == TOPICS - 1 else 0
            sent = published + TO_ROUTER + held - lead
            identity += 1
            router.append((router_clock(sent), BROKER, SUBSCRIBER, PACKET, identity))
            if lost:
                sent += RESENT_AFTER
                identity += 1
                router.append(
                    (router_clock(sent), BROKER, SUBSCRIBER, PACKET, identity)
                )
            client.append((sent + PATH, BROKER, SUBSCRIBER, PACKET, identity))
            client.append((sent + PATH + 50_000, SUBSCRIBER, BROKER, 40, 0))
            latency = TYPICAL_US + (held + (RESENT_AFTER if lost else 0) - lead) // 1000
            messages.append((topic, burst, published, latency))
    write_pcap(Path(f"{label}_router.pcap"), sorted(router))
    write_pcap(Path(f"{label}_client.pcap"), sorted(client))
    Path(f"{label}_messages.csv").write_text(
        "topic_idx,seq,publish_ns,latency_us\n"
        + "".join(f"{t},{s},{p},{lat}\n" for t, s, p, lat in messages)
    )
    Path(f"{label}_broker_quic_1.csv").write_text(
        "timestamp_ns,stream_data_blocked,data_blocked,streams_blocked_uni\n"
        "1,0,0,0\n2,0,0,0\n"
    )
    return str(label)


def test_messages_take_the_first_packets_sent_after_they_were_published():
    published = np.array([0, 0, 0, 0])
    times = np.array([1, 1, 9, 9])
    sizes = np.array([PACKET] * 4)
    assert hold_wait.first_sends(published, times, sizes, MESSAGE).tolist() == [
        0,
        1,
        2,
        3,
    ]


def test_a_packet_with_room_for_several_messages_carries_them_all():
    published = np.array([0, 0, 0, 20])
    times = np.array([1, 21])
    sizes = np.array([3 * MESSAGE + lost_packets.PACKET_OVERHEAD, PACKET])
    assert hold_wait.first_sends(published, times, sizes, MESSAGE).tolist() == [
        0,
        0,
        0,
        1,
    ]


def test_bytes_sent_with_nothing_waiting_are_not_kept_for_later_messages():
    published = np.array([10])
    times = np.array([1, 2, 11])
    sizes = np.array([PACKET] * 3)
    assert hold_wait.first_sends(published, times, sizes, MESSAGE).tolist() == [2]


def test_messages_without_a_packet_stay_unassigned():
    published = np.array([0, 5])
    assert hold_wait.first_sends(
        published, np.array([1]), np.array([PACKET]), MESSAGE
    ).tolist() == [0, -1]


def test_router_times_follow_a_drifting_client_clock():
    packet = lost_packets.Packet
    true_times = [index * MS for index in range(2000)]
    sent = [
        packet(router_clock(time), BROKER, SUBSCRIBER, PACKET, struct.pack(">I", index))
        for index, time in enumerate(true_times)
    ]
    received = [
        packet(time + PATH, BROKER, SUBSCRIBER, PACKET, struct.pack(">I", index))
        for index, time in enumerate(true_times)
        if index % 3
    ]
    times = np.array([p.time for p in sent], dtype=np.int64)
    arrivals = hold_wait.on_client_clock(
        times, *hold_wait.client_clock_offsets(sent, received)
    )
    assert np.abs(arrivals - (np.array(true_times) + PATH)).max() <= 100


def test_release_after_an_acknowledgement_is_recognised():
    acks = np.array([10 * MS, 30 * MS])
    release = np.array([10 * MS + 300_000, 20 * MS, 30 * MS - 200_000])
    assert hold_wait.after_ack(release, acks).tolist() == [True, False, True]


def test_a_run_is_split_into_hold_and_wait(tmp_path):
    record = hold_wait.analyse_run(write_run(tmp_path / "02r_holjitter_g2"))
    messages = BURSTS * TOPICS
    assert record["group"] == "g2"
    assert record["messages"] == messages
    assert record["assigned_share"] == 1.0
    assert record["median_ms"] == pytest.approx(TYPICAL_US / 1000)
    assert record["hold_ms"] == pytest.approx(4 * HELD_BY / MS / messages, abs=1e-3)
    assert record["wait_ms"] == pytest.approx(RESENT_AFTER / MS / messages, abs=1e-3)
    assert record["mean_ms"] == pytest.approx(
        record["median_ms"] + record["hold_ms"] + record["wait_ms"]
    )
    assert record["held_share"] == pytest.approx(4 / messages)
    assert record["lost_data_packets"] == 1
    assert record["messages_in_lost_packets"] == pytest.approx(1, abs=0.01)
    assert record["held_packets"] == 4
    assert record["held_packets_after_ack"] == 4
    assert record["other_packets_after_ack"] == 0
    assert record["blocked_events"] == 0


def test_messages_faster_than_the_typical_one_are_not_moved_to_the_next_burst(
    tmp_path,
):
    record = hold_wait.analyse_run(
        write_run(tmp_path / "02r_holjitter_g1", fastest_lead_us=700)
    )
    assert record["held_share"] == pytest.approx(4 / (BURSTS * TOPICS))


def test_blocked_events_are_counted_over_both_connections(tmp_path):
    label = tmp_path / "run"
    header = "timestamp_ns,stream_data_blocked,data_blocked,streams_blocked_uni\n"
    Path(f"{label}_broker_quic_1.csv").write_text(header + "1,0,0,0\n2,2,0,1\n")
    Path(f"{label}_broker_quic_2.csv").write_text(header + "1,0,4,0\n")
    assert hold_wait.blocked_events(str(label)) == 7


def test_cases_without_captures_report_latency_only(tmp_path):
    write_run(tmp_path / "02r_holjitter_g1")
    tcp = tmp_path / "02r_holjitter_g1" / "holjitter_router_tcp_jitter0_loss1pct_run1"
    Path(f"{tcp}_messages.csv").write_text(
        "topic_idx,seq,publish_ns,latency_us\n0,0,1,26000\n0,1,2,30000\n"
    )
    summary = hold_wait.summarise(tmp_path)
    assert set(summary["cases"]) == {"TCP 0 us", "per-publish 0 us"}
    assert summary["cases"]["TCP 0 us"]["mean_ms"]["mean"] == pytest.approx(28.0)
    assert summary["cases"]["TCP 0 us"]["hold_ms"]["n"] == 0
    assert summary["cases"]["per-publish 0 us"]["hold_ms"]["n"] == 1
    assert summary["held_packets"] == 4
    assert summary["held_packets_after_ack_share"] == 1.0
