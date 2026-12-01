"""Per-run summaries of the revision HOL runs (results-revision)."""

import csv
import json
import re
from pathlib import Path

import numpy as np

RESULTS = Path(__file__).resolve().parent.parent.parent / "results-revision"
RUN_RE = re.compile(r"(.+)_run(\d+)\.json")


def out_of_order_share(messages_csv: Path, warmup_seq: int) -> float:
    with messages_csv.open() as f:
        rows = sorted(
            (r for r in csv.DictReader(f) if int(r["seq"]) >= warmup_seq),
            key=lambda r: int(r["receive_ns"]),
        )
    highest = {}
    late = 0
    for r in rows:
        topic, seq = r["topic_idx"], int(r["seq"])
        if seq < highest.get(topic, -1):
            late += 1
        highest[topic] = max(highest.get(topic, -1), seq)
    return late / len(rows) if rows else float("nan")


def run_summary(path: Path, with_order: bool = False) -> dict:
    doc = json.loads(path.read_text())
    cfg, res = doc["config"], doc["results"]
    p99 = [t["p99_us"] / 1000 for t in res["topics"] if t.get("p99_us")]
    summary = {
        "p99": float(np.mean(p99)) if p99 else float("nan"),
        "delivered": res["measured_rate"] / cfg["rate"]
        if cfg["rate"]
        else float("nan"),
    }
    if with_order:
        warmup_seq = cfg["rate"] * cfg["warmup_secs"] // max(cfg["topics"], 1)
        messages = path.with_name(path.name.replace(".json", "_messages.csv"))
        summary["ooo"] = out_of_order_share(messages, warmup_seq)
    return summary


def cell_runs(directories, with_order: bool = False) -> dict:
    cells = {}
    for directory in directories:
        for path in sorted(Path(directory).glob("*_run*.json")):
            match = RUN_RE.fullmatch(path.name)
            if match:
                cells.setdefault(match.group(1), []).append(
                    run_summary(path, with_order)
                )
    return cells


def band(values) -> tuple:
    v = np.asarray(values, dtype=float)
    return float(np.median(v)), float(np.percentile(v, 10)), float(np.percentile(v, 90))
