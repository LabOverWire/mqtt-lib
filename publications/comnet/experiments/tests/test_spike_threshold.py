import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "analysis"))
import spike_threshold

MS = 1_000_000


@pytest.fixture(autouse=True)
def restore_thresholds(monkeypatch):
    monkeypatch.setattr(spike_threshold.excess, "TH", spike_threshold.excess.TH)
    monkeypatch.setattr(
        spike_threshold.excess, "N_SHIFTS", spike_threshold.excess.N_SHIFTS
    )


def test_a_lower_threshold_counts_delays_below_twice_the_median(tmp_path):
    path = tmp_path / "messages.csv"
    lines = ["topic_idx,seq,receive_ns,latency_us"]
    for sequence in range(400):
        for topic in range(4):
            delayed = sequence in (100, 237, 371) and topic < 3
            latency = 45_000 if delayed else 25_000
            arrival = sequence * 16 * MS + latency * 1000
            lines.append(f"{topic},{sequence},{arrival},{latency}")
    path.write_text("\n".join(lines) + "\n")
    assert spike_threshold.co_delayed((path, 4, 2.0)) == 0
    assert spike_threshold.co_delayed((path, 4, 1.5)) == pytest.approx(2, abs=0.2)
