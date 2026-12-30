import argparse
import importlib
import json
import math
import os
import statistics
import sys
from pathlib import Path

import numpy as np
from scipy import stats

ANALYSIS = Path(__file__).resolve().parent
sys.path.insert(0, str(ANALYSIS))

rerun_numbers = importlib.import_module("rerun_numbers")

RELATIVE_LIMIT = 0.10
P_LIMIT = 0.01
HOL_LOSSES = [0, 1, 2, 5]
THROUGHPUT_LOSSES = [0, 1, 2, 5, 10]
REFERENCE_SOURCES = {
    "tcp": [
        (
            "holsweep 8 topics 500 msg/s",
            "holsweep",
            "tcp",
            {"topics": "8", "holrate": "500"},
            None,
        ),
        ("holpayload 256 B", "holpayload", "tcp", {}, 256),
        ("holrto default floor", "holrto", "tcp", {"rto": "default"}, None),
    ],
    "quic-ctl": [
        (
            "holsweep 8 topics 500 msg/s",
            "holsweep",
            "quic-ctl",
            {"topics": "8", "holrate": "500"},
            None,
        ),
        ("holpayload 256 B", "holpayload", "quic-ctl", {}, 256),
        ("holemqx mqtt5-control", "holemqx", "mqtt5-control", {}, None),
    ],
    "quic-ptopic": [
        (
            "holsweep 8 topics 500 msg/s",
            "holsweep",
            "quic-ptopic",
            {"topics": "8", "holrate": "500"},
            None,
        ),
        ("holpayload 256 B", "holpayload", "quic-ptopic", {}, 256),
        (
            "holemqx mqtt5-pertopic (client publishes control-only there)",
            "holemqx",
            "mqtt5-pertopic",
            {},
            None,
        ),
    ],
    "quic-ppub": [
        (
            "holsweep 8 topics 500 msg/s",
            "holsweep",
            "quic-ppub",
            {"topics": "8", "holrate": "500"},
            None,
        ),
        ("holpayload 256 B", "holpayload", "quic-ppub", {}, 256),
    ],
}
THROUGHPUT_SOURCES = [
    ("tputwindow QoS 0 control", "tputwindow", {"qos": "0", "inflight": "64"}),
    ("tputmethod router", "tputmethod", {}),
    ("qos1 phase QoS 0", "qos1", {}),
]
SERIES_ARMS = ("tcp", "quic-ctl")
SERIES_LOSSES = (1, 5)
JITTER_SERIES = "holjitter jitter 0"


def values(numbers, phase, field, mode, config, loss, params, payload=None):
    found = []
    for cell in numbers["phases"].get(phase, {}).get("cells", {}).values():
        key = cell["key"]
        if (
            key["mode"] == mode
            and key["config"] == config
            and key["loss"] == loss
            and key["params"] == params
            and key["payload"] == payload
        ):
            found += [
                run[field]
                for run in cell["runs"]
                if run.get(field) is not None and not run.get("pacing_problem")
            ]
    return found


def mann_whitney_p(left, right):
    return float(stats.mannwhitneyu(left, right, alternative="two-sided").pvalue)


def welch_p(left, right):
    if len(left) < 2 or len(right) < 2:
        return None
    if statistics.pvariance(left) == 0 and statistics.pvariance(right) == 0:
        return 1.0 if left[0] == right[0] else 0.0
    p_value = np.asarray(stats.ttest_ind(left, right, equal_var=False)[1]).item()
    return None if math.isnan(p_value) else p_value


def compare(title, unit, centre, test, test_name, base_name, base, other_name, other):
    word = "median" if centre is statistics.median else "mean"
    sides = (
        f"{base_name} n={len(base)}"
        + (f" {word}={centre(base):.1f} {unit}" if base else "")
        + f" | {other_name} n={len(other)}"
        + (f" {word}={centre(other):.1f} {unit}" if other else "")
    )
    if not base or not other:
        return f"MISSING {title}: {sides}"
    relative = centre(other) / centre(base) - 1
    p_value = test(base, other)
    differs = abs(relative) > RELATIVE_LIMIT or (
        p_value is not None and p_value < P_LIMIT
    )
    shown = "not computed (n < 2)" if p_value is None else f"{p_value:.4g}"
    status = "DIFF" if differs else "PASS"
    return f"{status} {title}: {sides} | difference {relative:+.1%} | {test_name} p={shown}"


def planned(numbers, phase, params):
    cells = numbers["phases"].get(phase, {}).get("cells", {}).values()
    return any(cell["key"]["params"] == params for cell in cells)


def reference_lines(numbers):
    lines = []
    sweep = {"topics": "8", "holrate": "500"}
    in_sweep = planned(numbers, "holsweep", sweep)
    if "holsweep" in numbers["phases"] and not in_sweep:
        lines.append(
            "NOTE holsweep has no 8-topic 500 msg/s cell; the reference cell is not compared with it"
        )
    for config, sources in REFERENCE_SOURCES.items():
        for loss in HOL_LOSSES:
            base = values(
                numbers, "holref", "p99_ms", "router", config, loss, {"qos": "0"}
            )
            for name, phase, other_config, params, payload in sources:
                if phase == "holsweep" and not in_sweep:
                    continue
                other = values(
                    numbers,
                    phase,
                    "p99_ms",
                    "router",
                    other_config,
                    loss,
                    params,
                    payload,
                )
                if not base and not other:
                    continue
                lines.append(
                    compare(
                        f"reference cell p99 {config} loss {loss}%",
                        "ms",
                        statistics.median,
                        mann_whitney_p,
                        "Mann-Whitney",
                        "holref QoS 0",
                        base,
                        name,
                        other,
                    )
                )
    return lines


def kruskal_line(title, series):
    medians = [statistics.median(runs) for _, runs in series]
    sides = " | ".join(
        f"{name} n={len(runs)} median={median:.2f} ms"
        for (name, runs), median in zip(series, medians)
    )
    p_value = float(stats.kruskal(*[runs for _, runs in series]).pvalue)
    return (
        f"SERIES {title}: {sides}"
        f" | largest difference {max(medians) - min(medians):.2f} ms"
        f" | Kruskal-Wallis p={p_value:.4g}"
    )


def series_lines(numbers):
    lines = []
    for config in SERIES_ARMS:
        for loss in SERIES_LOSSES:
            series = [
                (
                    "holref QoS 0",
                    values(
                        numbers,
                        "holref",
                        "p99_ms",
                        "router",
                        config,
                        loss,
                        {"qos": "0"},
                    ),
                )
            ] + [
                (
                    name,
                    values(
                        numbers,
                        phase,
                        "p99_ms",
                        "router",
                        other_config,
                        loss,
                        params,
                        payload,
                    ),
                )
                for name, phase, other_config, params, payload in REFERENCE_SOURCES[
                    config
                ]
            ]
            series = [(name, runs) for name, runs in series if runs]
            title = f"reference cell p99 {config} loss {loss}%"
            if len(series) > 1:
                lines.append(kruskal_line(title, series))
            jitter = values(
                numbers,
                "holjitter",
                "p99_ms",
                "router",
                config,
                loss,
                {"jitter": "0"},
            )
            if series and jitter:
                lines.append(
                    kruskal_line(
                        f"{title} with {JITTER_SERIES}",
                        series + [(JITTER_SERIES, jitter)],
                    )
                )
    return lines


def throughput_lines(numbers):
    lines = []
    modes = sorted(
        {
            cell["key"]["mode"]
            for cell in numbers["phases"]
            .get("tputmethod", {})
            .get("cells", {})
            .values()
        }
    )
    if modes and "router" not in modes:
        lines.append(
            "NOTE tputmethod has no router mode (modes present: "
            + ", ".join(modes)
            + "); its cells are not compared with tput"
        )
    for config in ("tcp", "tls", "quic-main"):
        for loss in THROUGHPUT_LOSSES:
            base = values(numbers, "tput", "unique", "router", config, loss, {})
            for name, phase, params in THROUGHPUT_SOURCES:
                if phase == "tputmethod" and "router" not in modes:
                    continue
                other = values(numbers, phase, "unique", "router", config, loss, params)
                if not base and not other:
                    continue
                lines.append(
                    compare(
                        f"QoS 0 unique throughput {config} loss {loss}%",
                        "msg/s",
                        statistics.fmean,
                        welch_p,
                        "Welch",
                        "tput",
                        base,
                        name,
                        other,
                    )
                )
    return lines


def report(numbers):
    lines = reference_lines(numbers) + series_lines(numbers) + throughput_lines(numbers)
    counts = {
        status: sum(1 for line in lines if line.startswith(status))
        for status in ("PASS", "DIFF", "MISSING", "NOTE")
    }
    summary = " ".join(f"{status}={count}" for status, count in counts.items())
    return lines + [f"SUMMARY {summary}"]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", type=Path, default=rerun_numbers.DEFAULT_RESULTS)
    parser.add_argument("--numbers", type=Path)
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1)
    args = parser.parse_args()
    if args.numbers:
        numbers = json.loads(args.numbers.read_text())
    else:
        numbers = rerun_numbers.collect(args.results, args.jobs)
    print("\n".join(report(numbers)))


if __name__ == "__main__":
    main()
