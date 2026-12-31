import argparse
import csv
import importlib
import json
import math
import os
import random
import re
import statistics
import sys
from concurrent.futures import ProcessPoolExecutor
from itertools import combinations
from pathlib import Path

import numpy as np
from scipy import stats

ANALYSIS = Path(__file__).resolve().parent
sys.path.insert(0, str(ANALYSIS))
sys.path.insert(0, str(ANALYSIS / "figures"))

excess = importlib.import_module("hol_excess_decomposition")
limits_model = importlib.import_module("limits_model")
revision_runs = importlib.import_module("revision_runs")
accept = importlib.import_module("single_segment_accept")
fold = importlib.import_module("single_segment_fold")
tail_rto = importlib.import_module("tail_rto_correlation")

DEFAULT_RESULTS = ANALYSIS.parent / "results-revision"
DIRECTORY = re.compile(r"^\d\d[a-z]_[a-z0-9_]+_g(\d+)$")
RUN_SUFFIX = re.compile(r"_run(\d+)$")
LABEL_PAYLOAD = re.compile(r"_p(\d+)_loss")
RATED_PHASES = ("capped", "paced", "cleanrate")
SECTIONS = [
    ("Experiment 1: connection latency", ["connlat"]),
    (
        "Experiment 2: head-of-line blocking",
        [
            "holref",
            "holsweep",
            "holrto",
            "holemqx",
            "holpayload",
            "holpackets",
            "payloadpackets",
            "sweeppackets",
            "holjitter",
            "emqxpackets",
            "holgrid",
            "payload",
        ],
    ),
    (
        "Experiment 3: throughput under loss",
        ["tput", "tputmethod", "tputwindow", "qos1", "capped", "paced", "cleanrate"],
    ),
    ("Experiment 4: single-connection limits", ["limits"]),
]
STRATEGIES = {
    "quic-ctl": "control-only",
    "quic-ptopic": "per-topic",
    "quic-ppub": "per-publish",
}
EMQX_LAYOUT = {
    "emqx-control": "control",
    "mqtt5-control": "control",
    "emqx-substreams": "per-topic",
    "mqtt5-pertopic": "per-topic",
    "emqx-substreams-wildcard": "wildcard",
    "mqtt5-pertopic-wildcard": "per-topic",
}
LAYOUT_PHASES = ("holemqx", "emqxpackets")
SEQUENCE_RESTART_NS = 1_000_000_000
PACING_TOLERANCE = 0.02
WARMUP_S = 5.0
SKEW_MS = 20.0
EXCESS_SEED = 42
RUN_ERRORS = (OSError, ValueError, KeyError, TypeError, IndexError, ZeroDivisionError)


def load_json(path):
    return json.loads(Path(path).read_text())


def manifest_rows(directory):
    try:
        with open(directory / "manifest.csv", newline="") as handle:
            return {row["label"]: row for row in csv.DictReader(handle)}
    except OSError:
        return {}


def parse_params(text):
    pairs = (pair.partition("=") for pair in (text or "").split(";") if pair)
    return {name: value for name, _, value in pairs}


def cell_key(row):
    payload = row.get("payload") or ""
    if not payload:
        match = LABEL_PAYLOAD.search(row["label"])
        payload = match[1] if match else ""
    rated = row["phase"] in RATED_PHASES
    return {
        "phase": row["phase"],
        "mode": row["mode"],
        "config": row["config"],
        "loss": int(row["loss"]),
        "workload": row["workload"],
        "payload": int(payload) if payload else None,
        "rate": int(row["rate"]) if rated else None,
        "params": parse_params(row.get("params")),
    }


def discover(results, phases=None):
    tasks = []
    for directory in sorted(Path(results).iterdir()):
        match = DIRECTORY.match(directory.name)
        if not match or not directory.is_dir():
            continue
        for label, row in sorted(manifest_rows(directory).items()):
            run = RUN_SUFFIX.search(label)
            if run and (phases is None or row["phase"] in phases):
                tasks.append((str(directory), f"g{match[1]}", int(run[1]), row))
    return tasks


def quic_connections(directory, label):
    connections = []
    for path in sorted(directory.glob(f"{label}_broker_quic_*.csv")):
        with open(path, newline="") as handle:
            rows = list(csv.DictReader(handle))
        if rows:
            connections.append(rows)
    return connections


def quic_stats(directory, label):
    connections = quic_connections(directory, label)
    if not connections:
        return None
    last = [rows[-1] for rows in connections]
    rtt_medians = [
        statistics.median(int(r["rtt_us"]) for r in rows if r.get("rtt_us"))
        for rows in connections
    ]
    subscriber = max(connections, key=lambda rows: int(rows[-1]["sent_packets"]))
    sent = int(subscriber[-1]["sent_packets"])
    lost = int(subscriber[-1]["lost_packets"])
    return {
        "connections": len(connections),
        "sent_packets": sent,
        "lost_packets": lost,
        "lost_share": lost / sent if sent else None,
        "congestion_events": int(subscriber[-1]["congestion_events"]),
        "cwnd_median": statistics.median(int(r["cwnd"]) for r in subscriber),
        "rtt_ms_median": statistics.median(int(r["rtt_us"]) for r in subscriber)
        / 1000.0,
        "rtt_us_connection_medians": rtt_medians,
        "stream_data_blocked": max(int(r.get("stream_data_blocked", 0)) for r in last),
        "data_blocked": max(int(r.get("data_blocked", 0)) for r in last),
        "streams_blocked_uni": max(
            int(r.get("streams_blocked_uni") or 0) for r in last
        ),
    }


def host_timeouts(path):
    with open(path, newline="") as handle:
        counters = [
            int(r["tcp_timeouts"]) for r in csv.DictReader(handle) if r["tcp_timeouts"]
        ]
    return counters[-1] - counters[0] if counters else None


def tcp_info_stats(directory, label):
    sampler = directory / f"{label}_tcp_info.csv"
    if not sampler.exists():
        return None
    row = tail_rto.analyse_run(label, directory, WARMUP_S, SKEW_MS)
    keys = (
        "rto_ms_median",
        "rto_ms_min",
        "rto_events",
        "retrans_delta",
        "tail_rto_overlap",
        "rest_rto_overlap",
        "rto_lift",
    )
    return {"host_timeouts": host_timeouts(sampler)} | {k: row.get(k) for k in keys}


def stream_layout(messages, config, topics):
    with open(messages, newline="") as handle:
        rows = [(r["topic_idx"], r["stream_id"]) for r in csv.DictReader(handle)]
    pairs = len(set(rows))
    streams = len({stream for _, stream in rows if stream != "0"})
    expected = {"control": 0, "per-topic": topics, "wildcard": 1}[EMQX_LAYOUT[config]]
    return {
        "expected": EMQX_LAYOUT[config],
        "data_streams": streams,
        "topic_stream_pairs": pairs,
        "ok": streams == expected and pairs == topics,
    }


def burst_spread(messages):
    published = {}
    with open(messages, newline="") as handle:
        for row in csv.DictReader(handle):
            published.setdefault(row["seq"], []).append(int(row["publish_ns"]))
    spreads = []
    for times in published.values():
        times = np.sort(np.array(times, dtype=np.int64))
        restarts = np.flatnonzero(np.diff(times) > SEQUENCE_RESTART_NS) + 1
        spreads += [(burst[-1] - burst[0]) / 1e6 for burst in np.split(times, restarts)]
    if not spreads:
        return None
    return {
        "bursts": len(spreads),
        "median_ms": float(np.median(spreads)),
        "max_ms": float(max(spreads)),
    }


def co_occurrence(messages, topics):
    arrays = excess.load_topics(messages, topics)
    if not any(len(latency) for _, latency in arrays):
        return {"emulation_applied": False}
    if not excess.emulation_applied(arrays):
        return {"emulation_applied": False}
    spikes = excess.spikes_of(arrays)
    observed = excess.observed(spikes)
    chance = excess.null_ratio(spikes, random.Random(EXCESS_SEED))
    share = excess.stall_share(spikes)
    share_chance = excess.null_share(spikes, random.Random(EXCESS_SEED))
    return {
        "emulation_applied": True,
        "spikes": int(sum(len(s) for s in spikes)),
        "R": observed,
        "R0": chance,
        "E": observed - chance,
        "C": (observed - chance) / (1 - chance) if chance < 1 else 0.0,
        "S": share,
        "S0": share_chance,
        "P": (share - share_chance) / (1 - share_chance) if share_chance < 1 else 0.0,
        "K": (share - share_chance) * (len(spikes) - 1),
    }


def hol_run(directory, label, key):
    path = directory / f"{label}.json"
    config = load_json(path)["config"]
    messages = directory / f"{label}_messages.csv"
    traced = messages.exists()
    summary = revision_runs.run_summary(path, with_order=traced)
    results = load_json(path)["results"]
    medians = [t["p50_us"] / 1000 for t in results["topics"] if t.get("p50_us")]
    record = {
        "p99_ms": summary["p99"],
        "median_ms": statistics.mean(medians) if medians else None,
        "delivered": summary["delivered"],
        "delivered_kbytes_per_s": results["measured_rate"]
        * config["payload_size"]
        / 1000,
        "ooo": summary.get("ooo"),
        "measured_rate": results["measured_rate"],
        "offered_rate": config["rate"],
        "topics": config["topics"],
        "qos": config["qos"],
        "payload_size": config["payload_size"],
    }
    if traced:
        record |= co_occurrence(messages, config["topics"])
        record["burst_spread"] = burst_spread(messages)
    quic = quic_stats(directory, label)
    if quic:
        record["quic"] = quic
    tcp_info = tcp_info_stats(directory, label)
    if tcp_info:
        record["tcp_info"] = tcp_info
    if traced and key["config"] in EMQX_LAYOUT and key["phase"] in LAYOUT_PHASES:
        record["layout"] = stream_layout(messages, key["config"], config["topics"])
    return record


def client_cpu(path):
    rows = accept.csv_rows(path)
    busy = [float(r["cpu_busy"]) for r in rows if r.get("cpu_busy")]
    idle = [float(r["cpu_idle"]) for r in rows if r.get("cpu_idle")]
    return (
        accept.p95(busy) if busy else None,
        statistics.median(idle) if idle else None,
    )


def pacing_problem(key, publisher, offered):
    if key["rate"] is None:
        return None
    configured = int(publisher.get("config", {}).get("rate", 0) or 0)
    if configured != key["rate"]:
        return f"bench rate {configured} != planned {key['rate']}"
    if key["rate"] and abs(offered / key["rate"] - 1) > PACING_TOLERANCE:
        return f"paced at {offered:.0f}/s, target {key['rate']}/s"
    return None


def throughput_run(directory, label, key):
    subscriber = load_json(directory / f"{label}.json")
    publisher = load_json(directory / f"{label}_pub.json")
    subscribers = subscriber["config"].get("subscribers") or 1
    delivered = subscriber["results"]["throughput_avg"]
    offered = publisher["results"].get("offered_rate") or 0.0
    results = publisher["results"]
    elapsed, published = results.get("elapsed_secs"), results.get("published")
    cpu = accept.active_cpu(
        accept.csv_rows(directory / f"{label}_broker_resources.csv")
    )
    sub_busy, sub_idle = client_cpu(directory / f"{label}_sub_resources.csv")
    pub_busy, pub_idle = client_cpu(directory / f"{label}_pub_resources.csv")
    saturated = sub_busy is not None and sub_busy >= accept.CLIENT_BUSY_P95_MAX
    record = {
        "unique": delivered / subscribers,
        "deliveries": delivered,
        "subscribers": subscribers,
        "offered": offered,
        "publish_rate": published / elapsed if elapsed and published else None,
        "delivered_fraction": delivered / (subscribers * offered) if offered else None,
        "qos": subscriber["config"]["qos"],
        "broker_cpu": cpu,
        "cpu_us_per_delivered": cpu / 100 / delivered * 1e6
        if cpu and delivered and not saturated
        else None,
        "sub_busy_p95": sub_busy,
        "sub_idle_median": sub_idle,
        "pub_busy_p95": pub_busy,
        "pub_idle_median": pub_idle,
        "sub_saturated": saturated,
        "pacing_problem": pacing_problem(key, publisher, offered),
    }
    quic = quic_stats(directory, label)
    if quic:
        record["quic"] = quic
    return record


def connection_run(directory, label, key):
    results = load_json(directory / f"{label}.json")["results"]
    return {
        "p50_ms": results["p50_connect_us"] / 1000.0,
        "p95_ms": results["p95_connect_us"] / 1000.0,
        "p99_ms": results["p99_connect_us"] / 1000.0,
        "connections_per_sec": results["connections_per_sec"],
        "failed": results["failed"],
    }


RUNNERS = {"hol": hol_run, "conn": connection_run}


def analyse(task):
    directory, group, run, row = task
    key = cell_key(row)
    record = {
        "label": row["label"],
        "directory": Path(directory).name,
        "group": group,
        "run": run,
    }
    try:
        runner = RUNNERS.get(key["workload"], throughput_run)
        record |= runner(Path(directory), row["label"], key)
    except RUN_ERRORS as error:
        record["error"] = f"{type(error).__name__}: {error}"
    return key, record


def finite(values):
    return [
        float(v)
        for v in values
        if v is not None and not (isinstance(v, float) and math.isnan(v))
    ]


def mean_interval(values):
    values = finite(values)
    if not values:
        return {"n": 0, "mean": None, "half": None}
    if len(values) < 2:
        return {"n": 1, "mean": values[0], "half": None}
    half = float(stats.t.ppf(0.975, len(values) - 1) * stats.sem(values))
    return {"n": len(values), "mean": statistics.fmean(values), "half": half}


def spread(values):
    values = finite(values)
    if not values:
        return {"n": 0}
    return {
        "n": len(values),
        "median": float(np.median(values)),
        "mean": statistics.fmean(values),
        "min": min(values),
        "max": max(values),
        "p10": float(np.percentile(values, 10)),
        "p90": float(np.percentile(values, 90)),
    }


def by_group(runs, field, reducer):
    groups = {}
    for run in runs:
        if run.get(field) is not None:
            groups.setdefault(run["group"], []).append(run[field])
    return {group: reducer(values) for group, values in sorted(groups.items())}


def nested(runs, outer, field):
    return [run[outer][field] for run in runs if run.get(outer)]


def spearman(xs, ys):
    pairs = [(x, y) for x, y in zip(xs, ys) if x is not None and y is not None]
    if (
        len(pairs) < 3
        or len({x for x, _ in pairs}) < 2
        or len({y for _, y in pairs}) < 2
    ):
        return {"n": len(pairs), "rho": None, "p": None}
    rho, p_value = stats.spearmanr([x for x, _ in pairs], [y for _, y in pairs])
    return {
        "n": len(pairs),
        "rho": np.asarray(rho).item(),
        "p": np.asarray(p_value).item(),
    }


def hol_summary(runs):
    applied = [run for run in runs if run.get("emulation_applied")]
    summary = {
        "p99_ms": spread(run["p99_ms"] for run in runs),
        "p99_ms_group_median": by_group(runs, "p99_ms", statistics.median),
        "delivered": spread(run["delivered"] for run in runs),
        "median_ms": spread(run.get("median_ms") for run in runs),
        "delivered_kbytes_per_s": spread(
            run.get("delivered_kbytes_per_s") for run in runs
        ),
        "ooo": spread(run.get("ooo") for run in runs),
        "measured_rate": mean_interval(run["measured_rate"] for run in runs),
        "emulation_not_applied": [
            run["label"] for run in runs if run.get("emulation_applied") is False
        ],
    }
    for field in ("R", "R0", "E", "C", "S", "S0", "P", "K"):
        summary[field] = mean_interval(run[field] for run in applied)
    quic = [run for run in runs if run.get("quic")]
    if quic:
        summary["quic"] = {
            field: spread(nested(quic, "quic", field))
            for field in (
                "sent_packets",
                "lost_packets",
                "lost_share",
                "congestion_events",
                "cwnd_median",
                "rtt_ms_median",
            )
        }
    sampled = [run for run in runs if run.get("tcp_info")]
    if sampled:
        timeouts = nested(sampled, "tcp_info", "host_timeouts")
        summary["tcp_info"] = {
            "rto_ms_median": spread(nested(sampled, "tcp_info", "rto_ms_median")),
            "host_timeouts": spread(timeouts),
            "runs_without_timeout": sum(1 for value in timeouts if value == 0),
            "tail_rto_overlap": spread(nested(sampled, "tcp_info", "tail_rto_overlap")),
            "rest_rto_overlap": spread(nested(sampled, "tcp_info", "rest_rto_overlap")),
            "rto_lift": spread(nested(sampled, "tcp_info", "rto_lift")),
            "timeouts_vs_p99": spearman(timeouts, [r["p99_ms"] for r in sampled]),
        }
    spreads = [run["burst_spread"] for run in runs if run.get("burst_spread")]
    if spreads:
        summary["burst_spread_ms"] = {
            "runs": len(spreads),
            "median_of_run_medians": statistics.median(s["median_ms"] for s in spreads),
            "max": max(s["max_ms"] for s in spreads),
        }
    layouts = [run["layout"] for run in runs if run.get("layout")]
    if layouts:
        summary["layout"] = {
            "expected": layouts[0]["expected"],
            "ok": sum(1 for layout in layouts if layout["ok"]),
            "checked": len(layouts),
        }
    return summary


def throughput_summary(runs):
    paced = [run for run in runs if not run.get("pacing_problem")]
    clear = [run for run in paced if not run["sub_saturated"]]
    summary = {
        "unique": mean_interval(run["unique"] for run in paced)
        | spread(run["unique"] for run in paced),
        "unique_group_mean": by_group(paced, "unique", statistics.fmean),
        "unique_unsaturated": mean_interval(run["unique"] for run in clear),
        "offered": mean_interval(run["offered"] for run in paced),
        "publish_rate": mean_interval(run["publish_rate"] for run in paced),
        "delivered_fraction": mean_interval(run["delivered_fraction"] for run in paced),
        "broker_cpu": mean_interval(run["broker_cpu"] for run in paced),
        "unique_all_runs": mean_interval(run["unique"] for run in runs),
        "broker_cpu_all_runs": mean_interval(run["broker_cpu"] for run in runs),
        "cpu_us_per_delivered": mean_interval(
            run["cpu_us_per_delivered"] for run in paced
        ),
        "sub_busy_p95": spread(run["sub_busy_p95"] for run in paced),
        "sub_idle_median": spread(run["sub_idle_median"] for run in paced),
        "pub_busy_p95": spread(run["pub_busy_p95"] for run in paced),
        "sub_saturated": [run["label"] for run in paced if run["sub_saturated"]],
        "pacing_excluded": [
            {"label": run["label"], "reason": run["pacing_problem"]}
            for run in runs
            if run.get("pacing_problem")
        ],
    }
    return summary


def connection_summary(runs):
    return {
        "p50_ms": mean_interval(run["p50_ms"] for run in runs)
        | spread(run["p50_ms"] for run in runs),
        "p95_ms": mean_interval(run["p95_ms"] for run in runs)
        | spread(run["p95_ms"] for run in runs),
        "failed": sum(run["failed"] for run in runs),
    }


def limit_summary(key, runs):
    summary = throughput_summary(runs)
    rtts = [
        value
        for run in runs
        if run.get("quic")
        for value in run["quic"]["rtt_us_connection_medians"]
    ]
    rate = summary["publish_rate"]["mean"]
    strategy = STRATEGIES.get(key["config"])
    if not rtts or rate is None or strategy is None:
        return summary
    rtt = statistics.median(rtts) / 1e6
    topics = int(key["params"].get("topics", 8))
    limit = int(key["params"].get("streams", limits_model.DEFAULT_STREAM_LIMIT))
    window = int(key["params"].get("window", limits_model.DEFAULT_WINDOW))
    streams = 1 if strategy == "control-only" else topics
    stream = limits_model.stream_bound(strategy, topics, limit, window, rtt)
    connection = limits_model.connection_bound(rtt)
    predicted = limits_model.predicted_rate(stream, connection)
    summary["model"] = {
        "strategy": strategy,
        "rtt_ms": rtt * 1000.0,
        "stream_limit": limit,
        "stream_window": window,
        "credit_over_rtt": limit / rtt,
        "window_over_rtt": streams * window / rtt / limits_model.BYTES_PER_MESSAGE,
        "stream_bound": stream,
        "connection_bound": connection,
        "predicted": predicted,
        "binding": limits_model.binding_limit(strategy, stream, connection),
        "measured": rate,
        "measured_over_predicted": rate / predicted,
        "in_flight": rate * rtt,
        "stream_data_blocked": max(nested(runs, "quic", "stream_data_blocked")),
        "data_blocked": max(nested(runs, "quic", "data_blocked")),
        "streams_blocked_uni": max(nested(runs, "quic", "streams_blocked_uni")),
    }
    return summary


def summarise(key, runs):
    good = [run for run in runs if "error" not in run]
    if not good:
        return {}
    if key["workload"] == "hol":
        return hol_summary(good)
    if key["workload"] == "conn":
        return connection_summary(good)
    if key["workload"] == "tput1c":
        return limit_summary(key, good)
    return throughput_summary(good)


def arm_of(key):
    rto = key["params"].get("rto")
    return key["config"] + (f" rto={rto}" if rto else "")


def context_of(key):
    params = {k: v for k, v in key["params"].items() if k != "rto"}
    return json.dumps(
        [key["mode"], key["loss"], key["payload"], key["rate"], params], sort_keys=True
    )


def mann_whitney(left, right):
    left, right = finite(left), finite(right)
    if not left or not right:
        return None, None
    result = stats.mannwhitneyu(left, right, alternative="two-sided")
    return float(result.statistic), float(result.pvalue)


def context_fields(key):
    return {k: key[k] for k in ("mode", "loss", "payload", "rate")} | {
        "params": {k: v for k, v in key["params"].items() if k != "rto"}
    }


def run_values(cell, field):
    return finite(r.get(field) for r in cell["runs"] if "error" not in r)


def pairwise(cells, field="p99_ms"):
    contexts = {}
    for cell in cells.values():
        if cell["key"]["workload"] == "hol":
            contexts.setdefault(context_of(cell["key"]), []).append(cell)
    rows = []
    for members in contexts.values():
        for left, right in combinations(sorted(members, key=lambda c: c["id"]), 2):
            a = run_values(left, field)
            b = run_values(right, field)
            statistic, p_value = mann_whitney(a, b)
            if statistic is None:
                continue
            rows.append(
                {
                    "context": context_fields(left["key"]),
                    "a": arm_of(left["key"]),
                    "b": arm_of(right["key"]),
                    "n_a": len(a),
                    "n_b": len(b),
                    "median_a": float(np.median(a)),
                    "median_b": float(np.median(b)),
                    "u": statistic,
                    "p": p_value,
                }
            )
    return rows


def adjacent_steps(cells, field="K"):
    series = {}
    for cell in cells.values():
        key = cell["key"]
        if key["workload"] != "hol":
            continue
        for name, value in key["params"].items():
            if not value.isdigit():
                continue
            rest = {k: v for k, v in key["params"].items() if k != name}
            fixed = json.dumps(
                [key["mode"], key["config"], key["loss"], key["payload"], rest],
                sort_keys=True,
            )
            series.setdefault((name, fixed), []).append((int(value), cell))
    rows = []
    for (name, _), members in series.items():
        members.sort(key=lambda member: member[0])
        for (low, left), (high, right) in zip(members, members[1:]):
            a, b = run_values(left, field), run_values(right, field)
            statistic, p_value = mann_whitney(a, b)
            if statistic is None:
                continue
            key = left["key"]
            rows.append(
                {
                    "arm": arm_of(key),
                    "mode": key["mode"],
                    "loss": key["loss"],
                    "fixed": {k: v for k, v in key["params"].items() if k != name},
                    "varied": name,
                    "low": low,
                    "high": high,
                    "n_low": len(a),
                    "n_high": len(b),
                    "mean_low": statistics.fmean(a),
                    "mean_high": statistics.fmean(b),
                    "min_high": min(b),
                    "max_high": max(b),
                    "u": statistic,
                    "p": p_value,
                }
            )
    return rows


def tag_of(key):
    parts = [key["config"]]
    parts += [f"{k}={v}" for k, v in key["params"].items()]
    if key["rate"] is not None:
        parts.append(f"rate={key['rate']}")
    return " ".join(parts)


def ratio_entry(result, **fields):
    if not result:
        return None
    point, (low, high) = result
    return fields | {"ratio": point, "low": low, "high": high}


def fold_cells(cells):
    samples = {}
    for cell in cells.values():
        key = cell["key"]
        values = [
            (run["group"], run["unique"])
            for run in cell["runs"]
            if "error" not in run
            and not run.get("pacing_problem")
            and run.get("unique")
        ]
        if values:
            samples[(key["mode"], tag_of(key), key["loss"])] = values
    return samples


def derived(cells):
    samples = fold_cells(cells)
    modes = sorted({mode for mode, _, _ in samples})
    arms = sorted({arm for _, arm, _ in samples})
    losses = sorted({loss for _, _, loss in samples})
    out = {"same_loss_ratio": [], "degradation_1_to_10": [], "fold_ratio": []}
    out |= {"qos1_over_qos0": [], "paced_over_unpaced": []}
    for mode in modes:
        for arm in arms:
            out["degradation_1_to_10"].append(
                ratio_entry(
                    fold.cross_ratio(samples, (mode, arm, 1), (mode, arm, 10)),
                    mode=mode,
                    arm=arm,
                )
            )
        for reference in ("tls", "tcp"):
            for arm in arms:
                if not arm.startswith("quic"):
                    continue
                matched = reference_arm(arm, reference)
                for loss in losses:
                    out["same_loss_ratio"].append(
                        ratio_entry(
                            fold.same_loss_ratio(samples, mode, matched, arm, loss),
                            mode=mode,
                            numerator=arm,
                            denominator=matched,
                            loss=loss,
                        )
                    )
                out["fold_ratio"].append(
                    ratio_entry(
                        fold.fold_ratio(samples, mode, matched, arm, 1, 10),
                        mode=mode,
                        reference=matched,
                        quic=arm,
                    )
                )
        for arm in arms:
            base = qos0_arm(arm, arms)
            for loss in losses if base else []:
                out["qos1_over_qos0"].append(
                    ratio_entry(
                        fold.cross_ratio(
                            samples, (mode, arm, loss), (mode, base, loss)
                        ),
                        mode=mode,
                        numerator=arm,
                        denominator=base,
                        loss=loss,
                    )
                )
            if arm.endswith(" rate=20000"):
                unpaced = arm.replace(" rate=20000", " rate=0")
                for loss in losses:
                    out["paced_over_unpaced"].append(
                        ratio_entry(
                            fold.cross_ratio(
                                samples, (mode, arm, loss), (mode, unpaced, loss)
                            ),
                            mode=mode,
                            numerator=arm,
                            denominator=unpaced,
                            loss=loss,
                        )
                    )
    return {name: [r for r in rows if r] for name, rows in out.items()}


def reference_arm(arm, reference):
    config, _, rest = arm.partition(" ")
    suffix = "-q1" if config.endswith("-q1") else ""
    return f"{reference}{suffix}" + (f" {rest}" if rest else "")


def qos0_arm(arm, arms):
    if arm.endswith("-q1") and arm[:-3] in arms:
        return arm[:-3]
    config = arm.split(" ")[0]
    if " qos=1" in arm:
        matches = [a for a in arms if a.startswith(f"{config} qos=0")]
        return matches[0] if matches else None
    return None


def clean_mapping(mapping) -> dict:
    return {str(key): clean(value) for key, value in mapping.items()}


def clean(value):
    if isinstance(value, dict):
        return clean_mapping(value)
    if isinstance(value, (list, tuple)):
        return [clean(v) for v in value]
    if isinstance(value, np.generic):
        return clean(value.item())
    if isinstance(value, float) and not math.isfinite(value):
        return None
    return value


def collect(results, jobs=1, phases=None) -> dict:
    tasks = discover(results, phases)
    if jobs > 1 and len(tasks) > 1:
        with ProcessPoolExecutor(max_workers=jobs) as pool:
            analysed = list(pool.map(analyse, tasks, chunksize=4))
    else:
        analysed = [analyse(task) for task in tasks]
    phases = {}
    for key, record in analysed:
        cell_id = RUN_SUFFIX.sub("", record["label"])
        cells = phases.setdefault(key["phase"], {})
        cell = cells.setdefault(cell_id, {"id": cell_id, "key": key, "runs": []})
        cell["runs"].append(record)
    numbers = {"results": str(results), "phases": {}}
    for phase, cells in sorted(phases.items()):
        for cell in cells.values():
            cell["runs"].sort(key=lambda run: (run["group"], run["run"]))
            good = [run for run in cell["runs"] if "error" not in run]
            cell["n"] = len(good)
            cell["n_by_group"] = dict(
                sorted(
                    (group, sum(1 for run in good if run["group"] == group))
                    for group in {run["group"] for run in good}
                )
            )
            cell["errors"] = [
                {"label": run["label"], "error": run["error"]}
                for run in cell["runs"]
                if "error" in run
            ]
            cell["summary"] = summarise(cell["key"], cell["runs"])
        numbers["phases"][phase] = {
            "cells": dict(sorted(cells.items())),
            "pairwise": pairwise(cells),
            "pairwise_co_delayed": pairwise(cells, "K"),
            "adjacent_co_delayed": adjacent_steps(cells),
            "derived": derived(cells),
        }
    return clean_mapping(numbers)


def number(value, digits=1, scale=1.0):
    if value is None:
        return "-"
    return f"{value * scale:.{digits}f}"


def plus_minus(entry, digits=2, scale=1.0):
    if not entry or entry.get("mean") is None:
        return "-"
    half = "" if entry.get("half") is None else f" ±{entry['half'] * scale:.{digits}f}"
    return f"{entry['mean'] * scale:.{digits}f}{half}"


def interval(entry, digits=2):
    return f"{entry['ratio']:.{digits}f} [{entry['low']:.{digits}f}, {entry['high']:.{digits}f}]"


def cell_name(key):
    parts = [key["mode"], key["config"]]
    parts += [f"{k}={v}" for k, v in key["params"].items()]
    if key["payload"] is not None:
        parts.append(f"{key['payload']} B")
    if key["rate"] is not None:
        parts.append(f"rate={key['rate']}")
    return " ".join(parts)


def sort_key(cell):
    key = cell["key"]
    params = sorted(
        (k, float(v) if v.replace(".", "", 1).isdigit() else -1.0, v)
        for k, v in key["params"].items()
    )
    return (
        key["workload"],
        params,
        key["payload"] or 0,
        key["rate"] if key["rate"] is not None else -1,
        key["loss"],
        key["mode"],
        key["config"],
    )


def groups_text(cell):
    return " ".join(f"{g}:{n}" for g, n in cell["n_by_group"].items()) or "-"


def table(header, rows):
    lines = ["| " + " | ".join(header) + " |", "|" + "---|" * len(header)]
    lines += ["| " + " | ".join(str(v) for v in row) + " |" for row in rows]
    return lines + [""]


def hol_table(cells):
    header = [
        "cell",
        "loss %",
        "n",
        "groups",
        "p99 median ms",
        "mean",
        "min",
        "max",
        "p90",
        "delivered min",
        "median latency ms",
        "delivered kB/s",
        "out of order median %",
        "R",
        "R0",
        "E",
        "C",
        "S0",
        "P",
        "K",
    ]
    rows = []
    for cell in cells:
        s = cell["summary"]
        p99 = s.get("p99_ms", {})
        rows.append(
            [
                cell_name(cell["key"]),
                cell["key"]["loss"],
                cell["n"],
                groups_text(cell),
                number(p99.get("median")),
                number(p99.get("mean")),
                number(p99.get("min")),
                number(p99.get("max")),
                number(p99.get("p90")),
                number(s.get("delivered", {}).get("min"), 3),
                number(s.get("median_ms", {}).get("median")),
                number(s.get("delivered_kbytes_per_s", {}).get("median")),
                number(s.get("ooo", {}).get("median"), 2, 100.0),
                plus_minus(s.get("R")),
                plus_minus(s.get("R0")),
                plus_minus(s.get("E")),
                plus_minus(s.get("C")),
                plus_minus(s.get("S0")),
                plus_minus(s.get("P")),
                plus_minus(s.get("K")),
            ]
        )
    return table(header, rows)


def pairwise_table(rows, digits=1):
    header = ["context", "a", "b", "n a", "n b", "median a", "median b", "U", "p"]
    body = []
    for row in rows:
        context = row["context"]
        parts = [context["mode"], f"loss={context['loss']}"]
        parts += [f"{k}={v}" for k, v in context["params"].items()]
        if context["payload"] is not None:
            parts.append(f"{context['payload']} B")
        body.append(
            [
                " ".join(parts),
                row["a"],
                row["b"],
                row["n_a"],
                row["n_b"],
                number(row["median_a"], digits),
                number(row["median_b"], digits),
                number(row["u"]),
                f"{row['p']:.4g}",
            ]
        )
    return table(header, body)


def adjacent_table(rows):
    header = [
        "arm",
        "loss %",
        "fixed",
        "varied",
        "from",
        "to",
        "n from",
        "n to",
        "mean from",
        "mean to",
        "min to",
        "max to",
        "U",
        "p",
    ]
    body = [
        [
            f"{row['mode']} {row['arm']}",
            row["loss"],
            " ".join(f"{k}={v}" for k, v in row["fixed"].items()) or "-",
            row["varied"],
            row["low"],
            row["high"],
            row["n_low"],
            row["n_high"],
            number(row["mean_low"], 2),
            number(row["mean_high"], 2),
            number(row["min_high"], 2),
            number(row["max_high"], 2),
            number(row["u"]),
            f"{row['p']:.4g}",
        ]
        for row in rows
    ]
    return table(header, body)


def burst_spread_table(cells):
    header = [
        "cell",
        "loss %",
        "runs",
        "median of run medians ms",
        "max ms",
    ]
    rows = [
        [
            cell_name(cell["key"]),
            cell["key"]["loss"],
            cell["summary"]["burst_spread_ms"]["runs"],
            number(cell["summary"]["burst_spread_ms"]["median_of_run_medians"], 3),
            number(cell["summary"]["burst_spread_ms"]["max"], 3),
        ]
        for cell in cells
        if cell["summary"].get("burst_spread_ms")
    ]
    if not rows:
        return []
    title = "**Spread of the scheduled send times within a burst**"
    return [title, "", *table(header, rows)]


def quic_table(cells):
    header = [
        "cell",
        "loss %",
        "n",
        "packets sent median",
        "packets lost median",
        "lost share %",
        "congestion events median",
        "cwnd median bytes",
    ]
    rows = []
    for cell in cells:
        quic = cell["summary"].get("quic")
        if quic:
            rows.append(
                [
                    cell_name(cell["key"]),
                    cell["key"]["loss"],
                    quic["sent_packets"]["n"],
                    number(quic["sent_packets"]["median"], 0),
                    number(quic["lost_packets"]["median"], 0),
                    number(quic["lost_share"].get("median"), 2, 100.0),
                    number(quic["congestion_events"]["median"], 0),
                    number(quic["cwnd_median"]["median"], 0),
                ]
            )
    return table(header, rows) if rows else []


def tcp_info_table(cells):
    header = [
        "cell",
        "loss %",
        "n",
        "sampled RTO median ms",
        "host timeouts median",
        "min",
        "max",
        "runs without timeout",
        "Spearman rho (timeouts, p99)",
        "p",
        "tail overlap median",
        "rest overlap median",
    ]
    rows = []
    for cell in cells:
        info = cell["summary"].get("tcp_info")
        if info:
            rho = info["timeouts_vs_p99"]
            rows.append(
                [
                    cell_name(cell["key"]),
                    cell["key"]["loss"],
                    info["host_timeouts"]["n"],
                    number(info["rto_ms_median"].get("median")),
                    number(info["host_timeouts"].get("median")),
                    number(info["host_timeouts"].get("min"), 0),
                    number(info["host_timeouts"].get("max"), 0),
                    info["runs_without_timeout"],
                    number(rho["rho"], 2),
                    "-" if rho["p"] is None else f"{rho['p']:.4g}",
                    number(info["tail_rto_overlap"].get("median"), 3),
                    number(info["rest_rto_overlap"].get("median"), 3),
                ]
            )
    return table(header, rows) if rows else []


def layout_table(cells):
    header = ["cell", "loss %", "expected layout", "runs matching", "runs checked"]
    rows = [
        [
            cell_name(cell["key"]),
            cell["key"]["loss"],
            cell["summary"]["layout"]["expected"],
            cell["summary"]["layout"]["ok"],
            cell["summary"]["layout"]["checked"],
        ]
        for cell in cells
        if cell["summary"].get("layout")
    ]
    return table(header, rows) if rows else []


def throughput_table(cells):
    header = [
        "cell",
        "loss %",
        "n",
        "groups",
        "unique msg/s mean ±95%",
        "per-group means",
        "offered msg/s",
        "delivered fraction",
        "broker CPU %",
        "sub busy p95 max %",
        "sub idle median %",
        "sub-saturated runs",
        "unsaturated mean (n)",
    ]
    rows = []
    for cell in cells:
        s = cell["summary"]
        clear = s.get("unique_unsaturated", {})
        rows.append(
            [
                cell_name(cell["key"]),
                cell["key"]["loss"],
                s.get("unique", {}).get("n", 0),
                groups_text(cell),
                plus_minus(s.get("unique"), 0),
                " ".join(
                    f"{g}:{v:.0f}" for g, v in s.get("unique_group_mean", {}).items()
                ),
                plus_minus(s.get("offered"), 0),
                plus_minus(s.get("delivered_fraction"), 3),
                plus_minus(s.get("broker_cpu"), 0),
                number(s.get("sub_busy_p95", {}).get("max")),
                number(s.get("sub_idle_median", {}).get("median")),
                len(s.get("sub_saturated", [])),
                f"{number(clear.get('mean'), 0)} ({clear.get('n', 0)})",
            ]
        )
    return table(header, rows)


def all_runs_table(cells):
    header = ["cell", "loss %", "n", "unique msg/s mean ±95%", "broker CPU %"]
    rows = [
        [
            cell_name(cell["key"]),
            cell["key"]["loss"],
            cell["summary"]["unique_all_runs"]["n"],
            plus_minus(cell["summary"]["unique_all_runs"], 0),
            plus_minus(cell["summary"]["broker_cpu_all_runs"], 0),
        ]
        for cell in cells
        if cell["summary"]
    ]
    return ["**All runs, including those left out for pacing**", ""] + table(
        header, rows
    )


def limits_table(cells):
    header = [
        "cell",
        "loss %",
        "n",
        "publish msg/s mean ±95%",
        "delivered msg/s",
        "RTT ms",
        "stream bound",
        "connection bound",
        "predicted",
        "binding limit",
        "measured / predicted",
        "streams in flight",
        "stream data blocked",
        "data blocked",
        "streams blocked",
    ]
    rows = []
    for cell in cells:
        s = cell["summary"]
        model = s.get("model", {})
        rows.append(
            [
                cell_name(cell["key"]),
                cell["key"]["loss"],
                s.get("publish_rate", {}).get("n", 0),
                plus_minus(s.get("publish_rate"), 0),
                plus_minus(s.get("unique"), 0),
                number(model.get("rtt_ms")),
                number(model.get("stream_bound"), 0),
                number(model.get("connection_bound"), 0),
                number(model.get("predicted"), 0),
                model.get("binding", "-"),
                number(model.get("measured_over_predicted"), 2),
                number(model.get("in_flight"), 1),
                number(model.get("stream_data_blocked"), 0),
                number(model.get("data_blocked"), 0),
                number(model.get("streams_blocked_uni"), 0),
            ]
        )
    return table(header, rows)


def connection_table(cells):
    header = [
        "cell",
        "n",
        "groups",
        "p50 ms mean ±95%",
        "p50 median",
        "p95 ms mean ±95%",
        "p95 median",
        "failed connections",
    ]
    rows = []
    for cell in cells:
        s = cell["summary"]
        rows.append(
            [
                cell_name(cell["key"]),
                cell["n"],
                groups_text(cell),
                plus_minus(s.get("p50_ms")),
                number(s.get("p50_ms", {}).get("median"), 2),
                plus_minus(s.get("p95_ms")),
                number(s.get("p95_ms", {}).get("median"), 2),
                s.get("failed", "-"),
            ]
        )
    return table(header, rows)


def derived_tables(derived_rows):
    lines = []
    specs = [
        (
            "same_loss_ratio",
            "Delivered-rate ratio at equal loss (bootstrap 95% interval, blocked by group)",
            ["mode", "numerator", "denominator", "loss"],
        ),
        (
            "degradation_1_to_10",
            "Degradation from 1% to 10% loss, X(1%) / X(10%)",
            ["mode", "arm"],
        ),
        (
            "fold_ratio",
            "G' = [X_ref(1%) / X_ref(10%)] / [X_quic(1%) / X_quic(10%)]",
            ["mode", "reference", "quic"],
        ),
        (
            "qos1_over_qos0",
            "QoS 1 / QoS 0 delivered rate",
            ["mode", "numerator", "denominator", "loss"],
        ),
        (
            "paced_over_unpaced",
            "Paced 20000 msg/s / unpaced delivered rate",
            ["mode", "numerator", "denominator", "loss"],
        ),
    ]
    for name, title, fields in specs:
        rows = derived_rows.get(name) or []
        if not rows:
            continue
        lines += [f"**{title}**", ""]
        lines += table(
            fields + ["ratio [95% interval]"],
            [[row[field] for field in fields] + [interval(row)] for row in rows],
        )
    return lines


def flags(cells):
    lines = []
    saturated = [
        label for c in cells for label in c["summary"].get("sub_saturated", [])
    ]
    if saturated:
        lines += [
            f"Runs the subscriber-saturation rule would exclude ({len(saturated)}): "
            + ", ".join(saturated),
            "",
        ]
    excluded = [e for c in cells for e in c["summary"].get("pacing_excluded", [])]
    if excluded:
        lines += ["Runs left out for pacing:"]
        lines += [f"- {e['label']}: {e['reason']}" for e in excluded] + [""]
    unapplied = [
        label for c in cells for label in c["summary"].get("emulation_not_applied", [])
    ]
    if unapplied:
        lines += [
            "Runs left out of R, R0 and E (median latency below the emulated delay): "
            + ", ".join(unapplied),
            "",
        ]
    errors = [e for c in cells for e in c["errors"]]
    if errors:
        lines += ["Runs that could not be read:"]
        lines += [f"- {e['label']}: {e['error']}" for e in errors] + [""]
    return lines


def phase_markdown(phase, data):
    cells = sorted(data["cells"].values(), key=sort_key)
    runs = sum(cell["n"] for cell in cells)
    lines = [f"### {phase}", "", f"{len(cells)} cells, {runs} runs.", ""]
    hol = [c for c in cells if c["key"]["workload"] == "hol"]
    conn = [c for c in cells if c["key"]["workload"] == "conn"]
    single = [c for c in cells if c["key"]["workload"] == "tput1c"]
    tput = [c for c in cells if c["key"]["workload"] not in ("hol", "conn", "tput1c")]
    if conn:
        lines += connection_table(conn)
    if tput:
        lines += throughput_table(tput)
        if any(cell["summary"].get("pacing_excluded") for cell in tput):
            lines += all_runs_table(tput)
    if single:
        lines += limits_table(single)
    if hol:
        lines += hol_table(hol)
        for extra in (
            quic_table(hol),
            tcp_info_table(hol),
            layout_table(hol),
            burst_spread_table(hol),
        ):
            lines += extra
        if data["pairwise"]:
            lines += ["**Two-sided Mann-Whitney U on the per-run p99**", ""]
            lines += pairwise_table(data["pairwise"])
        if data.get("pairwise_co_delayed"):
            lines += [
                "**Two-sided Mann-Whitney U on the per-run number of"
                " co-delayed topics (K)**",
                "",
            ]
            lines += pairwise_table(data["pairwise_co_delayed"], 2)
        if data.get("adjacent_co_delayed"):
            lines += [
                "**Two-sided Mann-Whitney U on K between adjacent values of"
                " one parameter**",
                "",
            ]
            lines += adjacent_table(data["adjacent_co_delayed"])
    lines += derived_tables(data["derived"])
    return lines + flags(cells)


def markdown(numbers):
    lines = ["# Rerun numbers", "", f"Source: `{numbers['results']}`", ""]
    for title, phases in SECTIONS:
        lines += [f"## {title}", ""]
        present = [phase for phase in phases if phase in numbers["phases"]]
        if not present:
            lines += ["No data yet.", ""]
        for phase in present:
            lines += phase_markdown(phase, numbers["phases"][phase])
    other = sorted(
        set(numbers["phases"]) - {phase for _, phases in SECTIONS for phase in phases}
    )
    if other:
        lines += ["## Other phases", ""]
        for phase in other:
            lines += phase_markdown(phase, numbers["phases"][phase])
    return "\n".join(lines).rstrip() + "\n"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, default=DEFAULT_RESULTS)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    args = parser.parse_args()
    numbers = collect(args.results, args.jobs)
    args.out.mkdir(parents=True, exist_ok=True)
    (args.out / "numbers.json").write_text(json.dumps(numbers, indent=1) + "\n")
    (args.out / "numbers.md").write_text(markdown(numbers))
    runs = sum(
        cell["n"]
        for data in numbers["phases"].values()
        for cell in data["cells"].values()
    )
    print(f"{len(numbers['phases'])} phases, {runs} runs -> {args.out}")


if __name__ == "__main__":
    main()
