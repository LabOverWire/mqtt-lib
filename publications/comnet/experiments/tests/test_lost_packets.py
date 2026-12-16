import struct
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
import lost_packets


def packet(number, size):
    return lost_packets.Packet(number, 14567, 40000, size, number.to_bytes(8, "big"))


def test_a_packet_missing_between_two_received_ones_is_lost():
    sent = [packet(n, 1000) for n in range(6)]
    assert lost_packets.lost_packets(sent, [sent[0], sent[1], sent[3], sent[5]]) == [
        2,
        4,
    ]


def test_packets_merged_into_one_buffer_are_not_lost():
    sent = [packet(0, 1420), packet(1, 1420), packet(2, 600), packet(3, 1420)]
    merged = sent[0]._replace(size=1420 + 1420 + 600)
    assert lost_packets.lost_packets(sent, [merged, sent[3]]) == []


def test_the_packet_after_a_short_merged_buffer_is_lost():
    sent = [packet(0, 1420), packet(1, 1420), packet(2, 600), packet(3, 1420)]
    merged = sent[0]._replace(size=1420 + 1420)
    assert lost_packets.lost_packets(sent, [merged, sent[3]]) == [2]


@pytest.mark.parametrize(
    ("size", "payload", "topics"),
    [
        (161, 64, 1),
        (162, 64, 1),
        (842, 64, 6),
        (1114, 64, 8),
        (355, 256, 1),
        (1013, 256, 3),
        (1270, 256, 4),
        (1342, 256, 4),
        (1420, 256, 5),
        (1420, 1024, 2),
    ],
)
def test_topics_in_packet_follow_from_its_size(size, payload, topics):
    assert lost_packets.topics_in_packet(size, payload) == topics


def test_topics_above_median_uses_each_topics_own_median():
    rows = [(0, s, 0, 25_000.0) for s in range(9)] + [
        (1, s, 0, 40_000.0) for s in range(9)
    ]
    rows += [(0, 9, 0, 40_000.0), (1, 9, 0, 41_000.0)]
    assert lost_packets.topics_above_median(rows, 12.5) == {9: {0}}


def test_packet_size_is_the_length_on_the_wire(tmp_path):
    frame = (
        bytes(14)
        + bytes([0x45])
        + bytes(19)
        + struct.pack(">HHHH", 14567, 40000, 1428, 0)
        + b"ciphertext"
    )
    header = struct.pack(
        "<IHHiIII", lost_packets.send_holds.NANOSECOND_MAGIC, 2, 4, 0, 0, 64, 1
    )
    path = tmp_path / "packets.pcap"
    path.write_bytes(header + struct.pack("<IIII", 5, 7, len(frame), 42 + 1420) + frame)
    assert lost_packets.read_packets(path) == [
        lost_packets.Packet(5_000_000_007, 14567, 40000, 1420, b"ciphertext")
    ]


def test_a_delayed_topic_is_weighted_by_the_topics_in_its_packet():
    assert lost_packets.others_delayed_per_topic({1: 4}) == 0
    assert lost_packets.others_delayed_per_topic({5: 2}) == 4
    assert lost_packets.others_delayed_per_topic({1: 3, 3: 1}) == 1


def test_no_losses_give_no_number_of_others():
    assert lost_packets.others_delayed_per_topic({}) is None


def test_bursts_that_lost_several_packets_are_not_single_losses():
    assert lost_packets.single_losses({60: [1420], 61: [1420, 355]}) == {60: 1420}


def test_workload_labels_match_one_case_only(tmp_path):
    directory = tmp_path / "02q_sweeppackets_g1"
    directory.mkdir()
    prefix = "sweeppackets_router_quic-ptopic"
    for cell in (
        "topics32_holrate500_loss1pct",
        "topics32_holrate500_loss5pct",
        "topics2_holrate500_loss1pct",
    ):
        (directory / f"{prefix}_{cell}_run1_router.pcap").touch()
    assert lost_packets.workload_labels(tmp_path, 32, 500, 5) == [
        str(directory / f"{prefix}_topics32_holrate500_loss5pct_run1")
    ]
