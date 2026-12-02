import sys
from pathlib import Path

import matplotlib.pyplot as plt

sys.path.insert(0, str(Path(__file__).parent))
from rerun_data import HOL_ARMS, find, interval, run
from style import (
    TRANSPORT_COLORS,
    TRANSPORT_LABELS,
    TRANSPORT_MARKERS,
    apply_style,
    save_figure,
)

PHASES = ("holref", "holsweep")
LOSS = 1
REFERENCE_TOPICS = 8
REFERENCE_RATE = 500
TOPICS = [2, 4, 8, 16, 32]
RATES = [125, 250, 500, 1000, 2000]


def cell(data, config, topics, rate):
    if (topics, rate) == (REFERENCE_TOPICS, REFERENCE_RATE):
        return find(data, "holref", config, LOSS, qos=0)
    return find(data, "holsweep", config, LOSS, topics=topics, holrate=rate)


def plot_series(ax, data, field, points):
    for config, style_key in HOL_ARMS:
        means, halves = zip(
            *(
                interval(cell(data, config, topics, rate)["summary"][field])
                for topics, rate in points
            )
        )
        print(f"  {field} {config} " + " ".join(f"{m:.2f}" for m in means))
        ax.errorbar(
            range(len(points)),
            means,
            yerr=halves,
            fmt=TRANSPORT_MARKERS[style_key] + "-",
            color=TRANSPORT_COLORS[style_key],
            label=TRANSPORT_LABELS[style_key],
            markersize=7,
            capsize=3,
            linewidth=1.5,
            markeredgecolor="white",
            markeredgewidth=0.7,
            zorder=3,
        )
    ax.set_xticks(range(len(points)))


def draw(data, output_dir: Path):
    apply_style()
    fig, (ax1, ax2) = plt.subplots(2, 1, figsize=(5, 6.4))

    plot_series(ax1, data, "E", [(topics, REFERENCE_RATE) for topics in TOPICS])
    ax1.set_xlabel("Topics (streams)")
    ax1.set_ylabel("Excess co-occurrence $E$")
    ax1.set_xticklabels([str(t) for t in TOPICS])
    ax1.set_ylim(0, 1.0)
    ax1.text(
        0.03,
        0.06,
        "more isolated",
        transform=ax1.transAxes,
        fontsize=8,
        style="italic",
        color="0.4",
    )
    ax1.legend(loc="lower right", framealpha=0.9, fontsize=8)
    ax1.set_title("(a) Excess vs. topic count (500 msg/s)", fontsize=9)

    plot_series(ax2, data, "R0", [(REFERENCE_TOPICS, rate) for rate in RATES])
    ax2.set_xlabel("Offered rate (msg/s, 8 topics)")
    ax2.set_ylabel("Chance level $R_0$")
    ax2.set_xticklabels([str(r) for r in RATES])
    ax2.set_ylim(0, 0.6)
    ax2.set_title("(b) Chance level vs. offered rate", fontsize=9)

    fig.tight_layout()
    save_figure(fig, output_dir, "fig_hol_excess")


if __name__ == "__main__":
    run(draw, PHASES)
