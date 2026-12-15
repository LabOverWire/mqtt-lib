import argparse
import glob
import json
import random
import statistics
import sys
from multiprocessing import Pool
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import hol_excess_decomposition as excess

THRESHOLDS = (2.0, 1.75, 1.5)
SHIFTS = 20
SEED = 42
ARMS = ("tcp", "quic-ctl", "quic-ptopic", "quic-ppub")
REFERENCE = "02j_holref_g*/holref_router_{arm}_qos0_loss{loss}pct_run*_messages.csv"
SWEEP = (
    "02k_holsweep_g*/holsweep_router_{arm}_topics{topics}_holrate{rate}"
    "_loss1pct_run*_messages.csv"
)
CASES = [(8, 500, REFERENCE, loss) for loss in (1, 2, 5)] + [
    (topics, rate, SWEEP, 1)
    for topics, rate in ((8, 125), (8, 250), (8, 1000), (16, 500), (32, 500))
]


def co_delayed(job):
    path, topics, threshold = job
    excess.TH = threshold
    excess.N_SHIFTS = SHIFTS
    spikes = excess.spikes_of(excess.load_topics(path, topics))
    chance = excess.null_share(spikes, random.Random(SEED))
    return (excess.stall_share(spikes) - chance) * (topics - 1)


def summarise(results: Path):
    out = {}
    with Pool() as pool:
        for topics, rate, pattern, loss in CASES:
            for arm in ARMS:
                name = pattern.format(arm=arm, topics=topics, rate=rate, loss=loss)
                paths = sorted(glob.glob(str(results / name)))
                if not paths:
                    continue
                out[f"{arm} {topics} topics {rate} msg/s {loss}% loss"] = {
                    str(threshold): statistics.mean(
                        pool.map(
                            co_delayed, [(path, topics, threshold) for path in paths]
                        )
                    )
                    for threshold in THRESHOLDS
                }
    return out


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, required=True)
    arguments = parser.parse_args()
    json.dump(summarise(arguments.results), sys.stdout, indent=1)
