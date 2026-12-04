import random
import sys
from pathlib import Path

import numpy as np
import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
import hol_excess_decomposition as excess

MS = 1_000_000


def spikes(*topics):
    return [np.array(times, dtype=np.int64) * MS for times in topics]


def test_every_topic_stalling_together_gives_one():
    assert excess.stall_share(spikes([100, 500], [101, 502], [99, 498])) == 1.0


def test_topics_stalling_alone_give_zero():
    assert excess.stall_share(spikes([100], [300], [500])) == 0.0


def test_share_counts_the_other_topics_that_stall():
    per_topic = spikes([100], [101], [400], [700])
    assert excess.co_ratio(*excess.flatten(per_topic)) == pytest.approx(0.5)
    assert excess.stall_share(per_topic) == pytest.approx(2 / 12)


def test_window_edge_is_inclusive_and_one_topic_has_no_share():
    assert excess.stall_share(spikes([100], [110])) == 1.0
    assert excess.stall_share(spikes([100], [111])) == 0.0
    assert excess.stall_share(spikes([100, 200])) == 0.0


def test_chance_share_of_sparse_spikes_is_small():
    per_topic = spikes(
        *[[1000 * i + 37 * topic for i in range(1, 40)] for topic in range(4)]
    )
    assert excess.null_share(per_topic, random.Random(1)) < 0.1
