"""Per-run dot panels: one row per arm, one dot per run, median marked and labelled."""

import numpy as np
from matplotlib.ticker import LogLocator, NullFormatter, ScalarFormatter

LOG_SPAN = 4.0
DECADES_ONLY_SPAN = 15.0
JITTER = 0.24


def median_label(value: float) -> str:
    return f"{value:.1f}" if value < 100 else f"{value:.0f}"


def strip_panel(ax, arms, show_labels: bool, seed: int = 1) -> list:
    rng = np.random.default_rng(seed)
    medians = []
    lowest = min(min(values) for _, _, _, values, _ in arms)
    highest = max(max(values) for _, _, _, values, _ in arms)
    if highest / lowest > LOG_SPAN:
        ax.set_xscale("log")
        subs = (1.0,) if highest / lowest > DECADES_ONLY_SPAN else (1.0, 2.0, 5.0)
        ax.xaxis.set_major_locator(LogLocator(base=10, subs=subs))
        ax.xaxis.set_major_formatter(ScalarFormatter())
        ax.xaxis.set_minor_formatter(NullFormatter())
    for row, (_, color, marker, values, hollow) in enumerate(arms):
        values = np.asarray(values, dtype=float)
        hollow = np.asarray(
            hollow if hollow is not None else np.zeros(len(values)), dtype=bool
        )
        offsets = row + rng.uniform(-JITTER, JITTER, len(values))
        ax.scatter(
            values[~hollow],
            offsets[~hollow],
            s=13,
            color=color,
            marker=marker,
            alpha=0.75,
            edgecolor="white",
            linewidth=0.4,
            zorder=3,
        )
        ax.scatter(
            values[hollow],
            offsets[hollow],
            s=13,
            facecolor="white",
            edgecolor=color,
            marker=marker,
            linewidth=0.9,
            zorder=3,
        )
        median = float(np.median(values))
        medians.append(median)
        ax.plot(
            [median, median],
            [row - 0.36, row + 0.36],
            color="black",
            linewidth=1.6,
            zorder=4,
        )
        ax.annotate(
            median_label(median),
            (values.max(), row),
            xytext=(4, 0),
            textcoords="offset points",
            va="center",
            fontsize=7.5,
        )
    ax.set_yticks(range(len(arms)))
    ax.set_yticklabels([label for label, _, _, _, _ in arms] if show_labels else [])
    ax.set_ylim(len(arms) - 0.45, -0.55)
    ax.margins(x=0.2)
    ax.grid(axis="y", visible=False)
    ax.tick_params(axis="y", length=0)
    ax.tick_params(axis="x", labelsize=7.5)
    return medians
