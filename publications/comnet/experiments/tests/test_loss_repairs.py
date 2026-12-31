import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
import loss_repairs

MS = 1_000_000


def test_a_single_loss_is_placed_first_or_last_in_its_burst():
    burst_of_packet = [0, 0, 1, 1, 2, 2]
    since_arrival = [0, MS, 0, MS, 0, MS]
    lost = [True, False, False, True, False, False]
    assert loss_repairs.single_losses(burst_of_packet, since_arrival, lost, 3) == [
        loss_repairs.Loss(0, False),
        loss_repairs.Loss(1, True),
    ]


def test_bursts_with_two_losses_are_left_out():
    losses = loss_repairs.single_losses([0, 0], [0, MS], [True, True], 1)
    assert losses == []


def test_packets_sent_long_after_the_burst_do_not_count_as_its_last_packet():
    losses = loss_repairs.single_losses(
        [0, 0, 0], [0, MS, 30 * MS], [False, True, False], 1
    )
    assert losses == [loss_repairs.Loss(0, True)]


def test_packets_outside_the_recorded_bursts_are_ignored():
    losses = loss_repairs.single_losses([-1, 0, 1], [0, 0, 0], [True, False, True], 1)
    assert losses == []


def test_repair_kind_follows_the_longest_latency_of_the_burst():
    assert loss_repairs.repair(115.0) == "slow"
    assert loss_repairs.repair(55.0) == "fast"
    assert loss_repairs.repair(26.0) == "none"


def test_longest_latency_is_taken_over_the_topics_of_a_burst():
    rows = [(0, 7, 0, 26_000.0), (1, 7, 0, 115_000.0), (0, 8, 0, 27_000.0)]
    assert loss_repairs.longest_latency_ms(rows) == {7: 115.0, 8: 27.0}


def test_losses_are_counted_by_position_and_repair():
    summary = loss_repairs.summarise_losses(
        [(True, 115.0), (True, 114.0), (False, 55.0), (False, 30.0)]
    )
    assert summary["last_packet"] == {
        "losses": 2,
        "repaired_slow": 2,
        "repaired_fast": 0,
        "not_delayed": 0,
        "median_latency_ms": 114.5,
    }
    assert summary["other_packet"]["repaired_fast"] == 1
    assert summary["other_packet"]["not_delayed"] == 1


def test_sweep_reports_the_range_of_slow_shares_and_their_rank_correlation():
    runs = [
        {"p99_ms": 72.0, "slow_share": 0.007},
        {"p99_ms": 53.0, "slow_share": 0.004},
        {"p99_ms": 75.0, "slow_share": 0.008},
        {"p99_ms": 55.0, "slow_share": 0.005},
    ]
    summary = loss_repairs.summarise_sweep(runs)
    assert summary["slow_share_min"] == 0.004
    assert summary["slow_share_max"] == 0.008
    assert summary["spearman_rho"] == 1.0
    assert [run["p99_ms"] for run in summary["runs"]] == [53.0, 55.0, 72.0, 75.0]
