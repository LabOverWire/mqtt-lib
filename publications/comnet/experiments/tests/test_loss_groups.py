import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
import loss_groups

MS = 1_000_000


def trace(delayed):
    rows = []
    for seq in range(80):
        for topic in range(4):
            latency = 60_000.0 if (seq, topic) in delayed else 25_000.0
            rows.append((topic, seq, seq * 16 * MS + int(latency * 1000), latency))
    return rows


def test_topics_delayed_in_one_burst_form_one_group():
    bursts = loss_groups.spiking_topics_by_burst(trace({(60, 0), (60, 1), (70, 3)}), 4)
    assert bursts == {60: {0, 1}, 70: {3}}
    assert loss_groups.group_sizes(bursts) == {2: 1, 1: 1}


def test_no_delay_gives_no_group():
    assert loss_groups.spiking_topics_by_burst(trace(set()), 4) == {}


def test_bursts_queued_behind_a_delayed_burst_are_not_counted_again():
    delayed = {(60, 0), (60, 1), (61, 0), (61, 1), (62, 1), (70, 3)}
    bursts = loss_groups.spiking_topics_by_burst(trace(delayed), 4)
    assert loss_groups.first_bursts(bursts) == {60: {0, 1}, 70: {3}}
