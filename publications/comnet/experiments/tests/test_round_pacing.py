import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
import lost_packets
import round_pacing

MS = 1_000_000
S = 1_000_000_000


def packet(time_ms, source, destination, size=1200):
    return lost_packets.Packet(time_ms * MS, source, destination, size, b"")


def message(seq, published_s, latency_ms):
    return round_pacing.Message(seq, int(published_s * S), latency_ms)


def test_packets_split_into_rounds_and_groups():
    times = [t * MS for t in (0, 0.1, 0.2, 8, 8.1, 250, 250.1)]
    rounds = round_pacing.round_groups(times, 100 * MS)
    assert [[len(group) for group in groups] for groups in rounds] == [[3, 2], [2]]


def test_round_summary_counts_single_groups_and_gaps():
    times = [t * MS for t in (0, 1, 2, 10, 11, 250, 251)]
    summary = round_pacing.summarise_rounds(round_pacing.round_groups(times, 100 * MS))
    assert summary["rounds"] == 2
    assert summary["one_group_share"] == 0.5
    assert summary["packets_per_round_median"] == 3.5
    assert summary["first_group_packets_median"] == 2.5
    assert summary["gap_between_groups_median_ms"] == 8.0


def test_rounds_in_one_group_report_no_gap():
    summary = round_pacing.summarise_rounds(
        round_pacing.round_groups([0, MS // 10], 100 * MS)
    )
    assert summary["one_group_share"] == 1.0
    assert "gap_between_groups_median_ms" not in summary


def test_data_times_keep_the_busiest_connection_and_drop_small_packets():
    port = round_pacing.BROKER_PORT
    packets = [
        packet(0, 5000, port),
        packet(1, 5000, port),
        packet(2, 5000, port, size=60),
        packet(3, 6000, port),
        packet(4, port, 5000),
    ]
    assert round_pacing.data_times(packets, True) == [0, MS]
    assert round_pacing.data_times(packets, False) == [4 * MS]


def test_warmup_messages_are_not_measured():
    messages = [message(0, 1, 26), message(1, 5, 26), message(2, 6, 26)]
    assert [m.seq for m in round_pacing.measured(messages)] == [1, 2]


def test_late_share_and_delay_over_the_on_time_median():
    run = [message(seq, 6 + seq, 26.0) for seq in range(6)]
    run += [message(6, 12, 51.0), message(7, 13, 50.0)]
    summary = round_pacing.summarise_clean([run])
    assert summary["late_share"] == 0.25
    assert summary["delay_median_ms"] == 24.5


def test_last_late_message_and_rounds_with_one_late():
    run = []
    for seq in range(10):
        for topic in range(4):
            behind = topic == 0 and seq < 6 or seq == 2 and topic == 1
            run.append(message(seq, 5 + seq, 51.0 if behind else 26.0))
    rounds = round_pacing.late_rounds(run)
    assert rounds == {"last_late_s": 10.0, "rounds": 6, "rounds_with_one_late": 5}


def test_run_without_late_messages():
    run = [message(seq, 5 + seq, 26.0) for seq in range(4)]
    assert round_pacing.late_rounds(run)["last_late_s"] is None
    summary = round_pacing.summarise_clean([run])
    assert summary["late_share"] == 0.0
    assert "last_late_s" not in summary
