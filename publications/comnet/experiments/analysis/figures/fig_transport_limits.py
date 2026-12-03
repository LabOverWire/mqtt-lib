import sys
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np
from matplotlib.lines import Line2D

sys.path.insert(0, str(Path(__file__).parent))
sys.path.insert(0, str(Path(__file__).parent.parent))
from limits_model import (
    BINDING_LIMITS,
    COINCIDING,
    CONNECTION,
    STREAM_CREDIT,
    STREAM_WINDOW,
)
from rerun_data import MissingData, find, interval, run
from style import (
    STRATEGY_COLORS,
    STRATEGY_LABELS,
    STRATEGY_MARKERS,
    apply_style,
    save_figure,
)

PHASES = ("limits",)
LOSS = 2
DELAY = 25
CONFIGS = {
    "control-only": "quic-ctl",
    "per-topic": "quic-ptopic",
    "per-publish": "quic-ppub",
}
TOPIC_COUNTS = [1, 2, 4, 8, 16]
STREAM_LIMITS = [25, 100, 250, 1000]
FLAT_STREAM_LIMITS = [100, 250, 1000]
STREAM_WINDOWS = [131_072, 262_144, 1_048_576]
RATE_TICKS = [1, 3, 10, 30, 100]
LOG_HEADROOM = 2.0
LINEAR_HEADROOM = 1.15
COLLAPSE_TICKS = [1, 3, 10, 30, 100, 300]
CONNECTION_LABEL = "connection window $\\div$ RTT"
BINDING_MARKERS = {
    STREAM_CREDIT: "D",
    STREAM_WINDOW: "s",
    CONNECTION: "o",
    COINCIDING: "X",
}
COLLAPSE_SIZES = {"control-only": 28, "per-topic": 95, "per-publish": 50}


def limit_cell(data, strategy, topics, **params):
    return find(
        data,
        "limits",
        CONFIGS[strategy],
        LOSS,
        topics=topics,
        **params,
        delay=DELAY,
    )


def series(cells):
    means, halves = zip(*(interval(cell["summary"]["publish_rate"]) for cell in cells))
    return np.array(means) / 1000.0, np.array(halves) / 1000.0


def model(cells, field):
    return [cell["summary"]["model"][field] / 1000.0 for cell in cells]


def topic_sweep(data, output_dir: Path):
    apply_style()
    fig, ax = plt.subplots(1, 1, figsize=(4.5, 3.2))
    for strategy in CONFIGS:
        means, errs = series(
            [limit_cell(data, strategy, topics) for topics in TOPIC_COUNTS]
        )
        ax.errorbar(
            TOPIC_COUNTS,
            means,
            yerr=errs,
            marker=STRATEGY_MARKERS[strategy],
            color=STRATEGY_COLORS[strategy],
            label=STRATEGY_LABELS[strategy],
            linewidth=2,
            markersize=8,
            capsize=3,
        )
    ax.set_xscale("log", base=2)
    ax.set_xticks(TOPIC_COUNTS)
    ax.set_xticklabels([str(t) for t in TOPIC_COUNTS])
    ax.set_xlabel("Topics on the connection")
    ax.set_ylabel("Publish rate (K msg/s)")
    ax.set_ylim(bottom=0)
    ax.grid(True, axis="y", linewidth=0.4, alpha=0.4)
    ax.legend(loc="center right", bbox_to_anchor=(1.0, 0.55), fontsize=8)
    fig.tight_layout()
    save_figure(fig, output_dir, "fig_topic_sweep")


def limit_sweep(data, output_dir: Path):
    apply_style()
    fig, (ax_credit, ax_window) = plt.subplots(2, 1, figsize=(4.5, 5.6))

    credit_cells = [
        limit_cell(data, "per-publish", 8, streams=limit) for limit in STREAM_LIMITS
    ]
    means, errs = series(credit_cells)
    ax_credit.plot(
        STREAM_LIMITS,
        model(credit_cells, "credit_over_rtt"),
        linestyle="--",
        color="0.45",
        linewidth=1.5,
        label="credit $\\div$ RTT",
    )
    credit_connection = model(credit_cells, "connection_bound")
    ax_credit.plot(
        STREAM_LIMITS,
        credit_connection,
        linestyle="-.",
        color="0.45",
        linewidth=1.5,
        label=CONNECTION_LABEL,
    )
    ax_credit.errorbar(
        STREAM_LIMITS,
        means,
        yerr=errs,
        marker=STRATEGY_MARKERS["per-publish"],
        color=STRATEGY_COLORS["per-publish"],
        linewidth=2,
        markersize=8,
        capsize=3,
        label=STRATEGY_LABELS["per-publish"],
    )
    for strategy in ["control-only", "per-topic"]:
        flat, flat_errs = series(
            [
                limit_cell(data, strategy, 8, streams=limit)
                for limit in FLAT_STREAM_LIMITS
            ]
        )
        ax_credit.errorbar(
            FLAT_STREAM_LIMITS,
            flat,
            yerr=flat_errs,
            marker=STRATEGY_MARKERS[strategy],
            color=STRATEGY_COLORS[strategy],
            linewidth=2,
            markersize=8,
            capsize=3,
            label=STRATEGY_LABELS[strategy],
        )
    ax_credit.set_xscale("log")
    ax_credit.set_yscale("log")
    ax_credit.set_xticks(STREAM_LIMITS)
    ax_credit.set_xticklabels([str(limit) for limit in STREAM_LIMITS])
    ax_credit.set_ylim(top=LOG_HEADROOM * max(credit_connection))
    ax_credit.set_yticks(RATE_TICKS)
    ax_credit.set_yticklabels([str(tick) for tick in RATE_TICKS])
    ax_credit.set_xlabel("(a)  Concurrent stream limit")
    ax_credit.set_ylabel("Publish rate (K msg/s)")
    ax_credit.grid(True, axis="y", linewidth=0.4, alpha=0.4)
    ax_credit.legend(loc="lower right", fontsize=7)

    window_series = [
        (
            "control-only",
            8,
            STRATEGY_COLORS["control-only"],
            STRATEGY_MARKERS["control-only"],
            "-",
            "Control-only",
        ),
        (
            "per-topic",
            1,
            STRATEGY_COLORS["per-topic"],
            STRATEGY_MARKERS["per-topic"],
            "--",
            "Per-topic, 1 topic",
        ),
        ("per-topic", 8, STRATEGY_COLORS["per-topic"], "o", "-", "Per-topic, 8 topics"),
    ]
    x_kb = [w / 1024 for w in STREAM_WINDOWS]
    control_cells = [
        limit_cell(data, "control-only", 8, window=window) for window in STREAM_WINDOWS
    ]
    ax_window.plot(
        x_kb,
        model(control_cells, "window_over_rtt"),
        linestyle=":",
        color="0.45",
        linewidth=1.5,
        label="window $\\div$ RTT",
    )
    window_connection = model(control_cells, "connection_bound")
    ax_window.plot(
        x_kb,
        window_connection,
        linestyle="-.",
        color="0.45",
        linewidth=1.5,
        label=CONNECTION_LABEL,
    )
    for strategy, topics, color, marker, linestyle, label in window_series:
        means, errs = series(
            [
                limit_cell(data, strategy, topics, window=window)
                for window in STREAM_WINDOWS
            ]
        )
        ax_window.errorbar(
            x_kb,
            means,
            yerr=errs,
            marker=marker,
            color=color,
            linestyle=linestyle,
            linewidth=2,
            markersize=8,
            capsize=3,
            label=label,
        )
    ax_window.set_xscale("log", base=2)
    ax_window.set_xticks(x_kb)
    ax_window.set_xticklabels(["128", "256", "1024"])
    ax_window.set_ylim(0, LINEAR_HEADROOM * max(window_connection))
    ax_window.set_xlabel("(b)  Per-stream receive window (KB)")
    ax_window.set_ylabel("Publish rate (K msg/s)")
    ax_window.grid(True, axis="y", linewidth=0.4, alpha=0.4)
    ax_window.legend(loc="lower right", fontsize=7)

    fig.tight_layout()
    save_figure(fig, output_dir, "fig_transport_limits")


def model_collapse(data, output_dir: Path):
    apply_style()
    strategy_of = {config: strategy for strategy, config in CONFIGS.items()}
    modelled = [
        (strategy_of[cell["key"]["config"]], cell["summary"]["model"])
        for cell in data.get("limits", {}).get("cells", {}).values()
        if cell["summary"].get("model")
    ]
    if not modelled:
        raise MissingData("phase limits has no single-connection throughput runs")
    points = {}
    for strategy, entry in modelled:
        points.setdefault((strategy, entry["binding"]), []).append(
            (entry["predicted"] / 1000.0, entry["measured"] / 1000.0)
        )

    fig, ax = plt.subplots(1, 1, figsize=(4.5, 4.0))
    span = (0.7, 1.5 * COLLAPSE_TICKS[-1])
    diagonal = np.array(span)
    (bound,) = ax.plot(
        diagonal,
        diagonal,
        color="0.35",
        linewidth=1.2,
        zorder=1,
        label="binding limit",
    )
    for (strategy, binding), cells in points.items():
        xs, ys = zip(*cells)
        ax.scatter(
            xs,
            ys,
            s=COLLAPSE_SIZES[strategy],
            marker=BINDING_MARKERS[binding],
            facecolor="none",
            edgecolor=STRATEGY_COLORS[strategy],
            linewidth=1.3,
            zorder=3,
        )
    ax.set_xscale("log")
    ax.set_yscale("log")
    ax.set_xlim(*span)
    ax.set_ylim(*span)
    ax.set_xticks(COLLAPSE_TICKS)
    ax.set_xticklabels([str(t) for t in COLLAPSE_TICKS])
    ax.set_yticks(COLLAPSE_TICKS)
    ax.set_yticklabels([str(t) for t in COLLAPSE_TICKS])
    ax.set_xlabel("Rate allowed by the binding limit (K msg/s)")
    ax.set_ylabel("Measured rate (K msg/s)")
    ax.grid(True, linewidth=0.4, alpha=0.4)
    strategies = [
        Line2D(
            [],
            [],
            linestyle="",
            marker="o",
            markersize=7,
            markerfacecolor="none",
            markeredgewidth=1.3,
            color=STRATEGY_COLORS[strategy],
            label=STRATEGY_LABELS[strategy],
        )
        for strategy in CONFIGS
        if any(seen == strategy for seen, _ in points)
    ]
    bindings = [
        Line2D(
            [],
            [],
            linestyle="",
            marker=BINDING_MARKERS[binding],
            markersize=7,
            markerfacecolor="none",
            markeredgewidth=1.3,
            color="0.35",
            label=binding.capitalize(),
        )
        for binding in BINDING_LIMITS
        if any(seen == binding for _, seen in points)
    ]
    ax.add_artist(ax.legend(handles=[*strategies, bound], loc="upper left", fontsize=7))
    ax.legend(handles=bindings, loc="lower right", fontsize=7, title="Binding limit")
    fig.tight_layout()
    save_figure(fig, output_dir, "fig_model_collapse")


def draw(data, output_dir: Path):
    limit_sweep(data, output_dir)
    model_collapse(data, output_dir)
    topic_sweep(data, output_dir)


if __name__ == "__main__":
    run(draw, PHASES)
