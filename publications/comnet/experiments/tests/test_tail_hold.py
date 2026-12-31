import sys
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
import tail_hold


def test_messages_are_ordered_by_publish_time_then_latency(tmp_path):
    path = tmp_path / "run_messages.csv"
    path.write_text(
        "publish_ns,latency_us,topic_idx\n20,300,1\n10,500,0\n10,400,1\n20,300,0\n"
    )
    published, latency, topic = tail_hold.read_messages(path)
    assert published.tolist() == [10, 10, 20, 20]
    assert latency.tolist() == [400.0, 500.0, 300.0, 300.0]
    assert topic.tolist() == [1, 0, 1, 0]


def test_slowest_messages_are_chosen_within_each_topic():
    latency = np.concatenate([np.arange(200.0), 1000 + np.arange(200.0)])
    topic = np.repeat([0, 1], 200)
    tail = tail_hold.slowest(latency, topic)
    assert np.flatnonzero(tail).tolist() == [198, 199, 398, 399]


def test_tail_hold_is_the_mean_hold_of_the_slowest_messages():
    latency = np.concatenate([np.arange(200.0), 1000 + np.arange(200.0)])
    topic = np.repeat([0, 1], 200)
    hold = np.zeros(400)
    hold[[198, 199, 398, 399]] = [2.0, 4.0, 6.0, 8.0]
    hold[0] = 50.0
    assert tail_hold.tail_hold(hold, latency, topic) == 5.0


def test_case_summary_gives_median_and_range_over_runs():
    assert tail_hold.summarise_case([4.0, 1.0, 10.0]) == {
        "runs": 3,
        "tail_hold_ms_median": 4.0,
        "tail_hold_ms_min": 1.0,
        "tail_hold_ms_max": 10.0,
    }
