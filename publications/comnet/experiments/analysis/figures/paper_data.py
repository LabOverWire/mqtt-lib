import argparse
import importlib
import os
import sys
from pathlib import Path

FIGURES = Path(__file__).resolve().parent
sys.path.insert(0, str(FIGURES.parent))

paper_numbers = importlib.import_module("paper_numbers")
lost_packets = importlib.import_module("lost_packets")
hold_wait = importlib.import_module("hold_wait")

CAPTURE_PHASES = {"holpackets", "sweeppackets"}
JITTER_PHASE = "holjitter"

HOL_ARMS = [
    ("tcp", "tcp"),
    ("quic-ctl", "quic-control"),
    ("quic-ptopic", "quic-pertopic"),
    ("quic-ppub", "quic-perpub"),
]


class MissingData(Exception):
    pass


def parse_args():
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, default=paper_numbers.DEFAULT_RESULTS)
    parser.add_argument("--out", type=Path, default=FIGURES / "output")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    return parser.parse_args()


def load(results, phases, jobs):
    if not results.is_dir():
        raise MissingData(f"results directory not found: {results}")
    data = paper_numbers.collect(results, jobs, phases)["phases"]
    if CAPTURE_PHASES <= set(phases):
        data["lost_packets"] = lost_packets.workloads(results)
    if JITTER_PHASE in phases:
        data["hold_wait"] = hold_wait.summarise(results, jobs)["cases"]
    return data


def good_runs(cell):
    return [run for run in cell["runs"] if "error" not in run]


def find(data, phase, config, loss, mode="router", payload=None, **params):
    wanted = {name: str(value) for name, value in params.items()}
    for cell in data.get(phase, {}).get("cells", {}).values():
        key = cell["key"]
        if (
            key["config"] == config
            and key["loss"] == loss
            and key["mode"] == mode
            and key["payload"] == payload
            and key["params"] == wanted
            and cell["n"]
        ):
            return cell
    described = [mode, config, *(f"{name}={value}" for name, value in wanted.items())]
    if payload is not None:
        described.append(f"{payload} B")
    raise MissingData(
        f"phase {phase} has no runs for {' '.join(described)} at {loss}% loss"
    )


def values(cell, field):
    return [run[field] for run in good_runs(cell) if run.get(field) is not None]


def interval(entry):
    if entry.get("mean") is None:
        return float("nan"), 0.0
    return entry["mean"], entry.get("half") or 0.0


def run(draw, phases):
    args = parse_args()
    try:
        data = load(args.results, phases, args.jobs)
        args.out.mkdir(parents=True, exist_ok=True)
        draw(data, args.out)
    except MissingData as missing:
        sys.exit(f"{Path(sys.argv[0]).name}: {missing}")
