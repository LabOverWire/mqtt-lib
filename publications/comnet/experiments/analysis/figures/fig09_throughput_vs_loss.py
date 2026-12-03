import sys
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np
from matplotlib.ticker import FixedLocator, FuncFormatter, NullLocator

sys.path.insert(0, str(Path(__file__).parent))
from rerun_data import MissingData, find, interval, run
from style import (
    THROUGHPUT_COLORS,
    THROUGHPUT_LABELS,
    THROUGHPUT_MARKERS,
    THROUGHPUT_ORDER,
    apply_style,
    save_figure,
)

PHASES = ("tput", "tputmethod")
LOSS_RATES = [0, 1, 2, 5, 10]
LOSS_LABELS = ["0%", "1%", "2%", "5%", "10%"]
LOSSY_RATES = [1, 2, 5, 10]
Y_TICKS = [500, 1000, 2000, 5000, 10000, 20000, 50000]
CONFIGS = {
    "tcp": "tcp",
    "tls": "tls",
    "quic-control-only": "quic-main",
    "quic-per-topic": "quic-main-ptopic",
    "quic-per-publish": "quic-main-ppub",
}
PER_PACKET = ("tput", "router")
PER_BUFFER = ("tputmethod", "legacy")
PER_BUFFER_STRATEGIES = ["tls", "quic-control-only"]
RATIO_NUMERATOR = "quic-control-only"
RATIO_DENOMINATOR = "tls"


def series(data, source, strategy, losses):
    phase, mode = source
    points = [
        (
            loss,
            *interval(
                find(data, phase, CONFIGS[strategy], loss, mode=mode)["summary"][
                    "unique"
                ]
            ),
        )
        for loss in losses
    ]
    return [np.array(column) for column in zip(*points)]


def ratios(data, source, losses):
    phase, mode = source
    by_loss = {
        row["loss"]: row["ratio"]
        for row in data.get(phase, {}).get("derived", {}).get("same_loss_ratio", [])
        if row["mode"] == mode
        and row["numerator"] == CONFIGS[RATIO_NUMERATOR]
        and row["denominator"] == CONFIGS[RATIO_DENOMINATOR]
    }
    absent = [loss for loss in losses if loss not in by_loss]
    if absent:
        raise MissingData(
            f"phase {phase} has no {mode} QUIC/TLS ratio at {absent}% loss"
        )
    return [by_loss[loss] for loss in losses]


def draw(data, output_dir: Path):
    apply_style()
    per_packet = {
        strategy: series(data, PER_PACKET, strategy, LOSS_RATES)
        for strategy in THROUGHPUT_ORDER
    }
    per_buffer = {
        strategy: series(data, PER_BUFFER, strategy, LOSSY_RATES)
        for strategy in PER_BUFFER_STRATEGIES
    }
    ratio_lines = [
        (
            LOSS_RATES,
            ratios(data, PER_PACKET, LOSS_RATES),
            "-",
            "Per-packet loss",
            -11,
        ),
        (
            LOSSY_RATES,
            ratios(data, PER_BUFFER, LOSSY_RATES),
            "--",
            "Per-buffer loss on broker egress",
            7,
        ),
    ]

    fig, (ax, ratio_ax) = plt.subplots(
        2, 1, figsize=(7, 6.4), height_ratios=[3, 2], sharex=True
    )
    for strategy in THROUGHPUT_ORDER:
        color = THROUGHPUT_COLORS[strategy]
        if strategy in per_buffer:
            x, mean, _ = per_buffer[strategy]
            ax.plot(x, mean, linestyle="--", color=color, alpha=0.35, linewidth=1.0)
        x, mean, half = per_packet[strategy]
        ax.errorbar(
            x,
            mean,
            yerr=half,
            marker=THROUGHPUT_MARKERS[strategy],
            color=color,
            label=THROUGHPUT_LABELS[strategy],
            linewidth=1.5,
            markersize=5,
            capsize=3,
        )
        print(f"  {strategy} " + " ".join(f"{value:.0f}" for value in mean))

    ax.plot(
        [],
        [],
        linestyle="--",
        color="grey",
        alpha=0.5,
        label="Per-buffer loss on broker egress",
    )
    ax.set_yscale("log")
    ax.yaxis.set_major_locator(FixedLocator(Y_TICKS))
    ax.yaxis.set_minor_locator(NullLocator())
    ax.yaxis.set_major_formatter(FuncFormatter(lambda value, _: f"{value / 1000:g}K"))
    ax.set_ylim(Y_TICKS[0], 80000)
    ax.set_ylabel("Delivered throughput (unique msg/s)")
    ax.legend(loc="best", framealpha=0.9)
    ax.set_title("(a) Delivered throughput", fontsize=10)

    quic_color = THROUGHPUT_COLORS[RATIO_NUMERATOR]
    for losses, values, style, label, offset in ratio_lines:
        print(f"  quic/tls {label}: " + " ".join(f"{r:.2f}" for r in values))
        ratio_ax.plot(
            losses,
            values,
            linestyle=style,
            marker=THROUGHPUT_MARKERS[RATIO_NUMERATOR],
            color=quic_color,
            alpha=1.0 if style == "-" else 0.55,
            linewidth=1.5,
            markersize=5,
            label=label,
        )
        for loss, ratio in zip(losses, values):
            ratio_ax.annotate(
                f"{ratio:.2f}",
                (loss, ratio),
                xytext=(0, offset),
                textcoords="offset points",
                ha="center",
                fontsize=8,
            )
    ratio_ax.axhline(1.0, color="0.5", linewidth=0.8)
    ratio_ax.set_ylim(0.8, 3.4)
    ratio_ax.set_ylabel("QUIC control-only / TCP+TLS")
    ratio_ax.set_xlabel("Packet loss rate")
    ratio_ax.set_xticks(LOSS_RATES)
    ratio_ax.set_xticklabels(LOSS_LABELS)
    ratio_ax.legend(loc="upper left", framealpha=0.9)
    ratio_ax.set_title(
        "(b) QUIC control-only's throughput relative to TCP+TLS", fontsize=10
    )

    fig.tight_layout()
    save_figure(fig, output_dir, "fig09_throughput_vs_loss")


if __name__ == "__main__":
    run(draw, PHASES)
