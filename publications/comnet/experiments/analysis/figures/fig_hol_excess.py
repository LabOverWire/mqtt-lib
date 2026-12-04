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
RATES = [125, 250, 500, 1000]
LOSSES = [1, 2, 5]
Y_LABEL = "Coupling index $C$"


def cell(data, config, topics, rate, loss):
    if (topics, rate) == (REFERENCE_TOPICS, REFERENCE_RATE):
        return find(data, "holref", config, loss, qos=0)
    return find(data, "holsweep", config, loss, topics=topics, holrate=rate)


def plot_series(ax, data, field, points):
    for config, style_key in HOL_ARMS:
        means, halves = zip(
            *(
                interval(cell(data, config, topics, rate, loss)["summary"][field])
                for topics, rate, loss in points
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


def isolation_hint(ax, x, align):
    ax.text(
        x,
        0.05,
        "more isolated",
        ha=align,
        transform=ax.transAxes,
        fontsize=8,
        style="italic",
        color="0.4",
    )


def draw(data, output_dir: Path):
    apply_style()
    fig, (ax_topics, ax_rate, ax_loss) = plt.subplots(1, 3, figsize=(7.0, 2.6))
    by_topics = [(topics, REFERENCE_RATE, LOSS) for topics in TOPICS]
    by_rate = [(REFERENCE_TOPICS, rate, LOSS) for rate in RATES]
    by_loss = [(REFERENCE_TOPICS, REFERENCE_RATE, loss) for loss in LOSSES]

    plot_series(ax_topics, data, "C", by_topics)
    ax_topics.set_xlabel(f"(a)  Topics\n{REFERENCE_RATE} msg/s, {LOSS}% loss")
    ax_topics.set_ylabel(Y_LABEL)
    ax_topics.set_xticklabels([str(t) for t in TOPICS])
    ax_topics.set_ylim(0, 1.05)
    isolation_hint(ax_topics, 0.04, "left")

    plot_series(ax_rate, data, "C", by_rate)
    ax_rate.set_xlabel(
        f"(b)  Offered rate (msg/s)\n{REFERENCE_TOPICS} topics, {LOSS}% loss"
    )
    ax_rate.set_xticklabels([str(r) for r in RATES])
    ax_rate.set_ylim(0, 1.05)
    isolation_hint(ax_rate, 0.96, "right")

    plot_series(ax_loss, data, "C", by_loss)
    ax_loss.set_xlabel(
        f"(c)  Packet loss (%)\n{REFERENCE_TOPICS} topics, {REFERENCE_RATE} msg/s"
    )
    ax_loss.set_xticklabels([str(loss) for loss in LOSSES])
    ax_loss.set_ylim(0, 1.05)
    isolation_hint(ax_loss, 0.96, "right")

    handles, labels = ax_topics.get_legend_handles_labels()
    fig.legend(
        handles,
        labels,
        loc="upper center",
        ncol=len(labels),
        fontsize=8,
        frameon=False,
    )
    fig.tight_layout(rect=(0, 0, 1, 0.92))
    save_figure(fig, output_dir, "fig_hol_excess")


if __name__ == "__main__":
    run(draw, PHASES)
