import sys
from pathlib import Path

import matplotlib.pyplot as plt

sys.path.insert(0, str(Path(__file__).parent))
from rerun_data import HOL_ARMS, MissingData, find, interval, run
from style import (
    TRANSPORT_COLORS,
    TRANSPORT_LABELS,
    TRANSPORT_MARKERS,
    apply_style,
    save_figure,
)

PHASES = ("holref", "holsweep", "holpackets", "sweeppackets")
LOSS = 1
REFERENCE_TOPICS = 8
REFERENCE_RATE = 500
TOPICS = [2, 4, 8, 16, 32]
RATES = [125, 250, 500, 1000]
LOSSES = [1, 2, 5]
Y_LABEL = "Other topics delayed\nwith a delayed topic"
ALL_OTHERS_STYLE = {"color": "0.45", "linestyle": ":", "linewidth": 1.0, "zorder": 1}

CONTENTS_LABEL = "Per-topic, from lost packets' contents"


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


def plot_contents(ax, data, points):
    missing = [point for point in points if point not in data["lost_packets"]]
    if missing:
        raise MissingData(f"no packet captures for (topics, rate, loss) {missing}")
    expected = [data["lost_packets"][point]["others_from_contents"] for point in points]
    print("  from lost packets " + " ".join(f"{value:.2f}" for value in expected))
    ax.plot(
        range(len(points)),
        expected,
        linestyle="--",
        linewidth=1.2,
        color=TRANSPORT_COLORS["quic-pertopic"],
        marker=TRANSPORT_MARKERS["quic-pertopic"],
        markersize=6,
        markerfacecolor="white",
        markeredgewidth=1.2,
        label=CONTENTS_LABEL,
        zorder=4,
    )


def all_others(ax, counts, label_at):
    ax.plot(range(len(counts)), [count - 1 for count in counts], **ALL_OTHERS_STYLE)
    ax.annotate(
        "all others",
        (label_at, counts[label_at] - 1),
        xytext=(-4, 4),
        textcoords="offset points",
        ha="right",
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

    plot_series(ax_topics, data, "K", by_topics)
    plot_contents(ax_topics, data, by_topics)
    all_others(ax_topics, TOPICS, 3)
    ax_topics.set_xlabel(f"(a)  Topics\n{REFERENCE_RATE} msg/s, {LOSS}% loss")
    ax_topics.set_ylabel(Y_LABEL)
    ax_topics.set_xticklabels([str(t) for t in TOPICS])
    ax_topics.set_ylim(0, 16)

    plot_series(ax_rate, data, "K", by_rate)
    plot_contents(ax_rate, data, by_rate)
    all_others(ax_rate, [REFERENCE_TOPICS] * len(RATES), 1)
    ax_rate.set_xlabel(
        f"(b)  Offered rate (msg/s)\n{REFERENCE_TOPICS} topics, {LOSS}% loss"
    )
    ax_rate.set_xticklabels([str(r) for r in RATES])
    ax_rate.set_ylim(0, 8)

    plot_series(ax_loss, data, "K", by_loss)
    plot_contents(ax_loss, data, by_loss)
    all_others(ax_loss, [REFERENCE_TOPICS] * len(LOSSES), 1)
    ax_loss.set_xlabel(
        f"(c)  Packet loss (%)\n{REFERENCE_TOPICS} topics, {REFERENCE_RATE} msg/s"
    )
    ax_loss.set_xticklabels([str(loss) for loss in LOSSES])
    ax_loss.set_ylim(0, 8)

    entries = list(zip(*ax_topics.get_legend_handles_labels()))
    entries.sort(key=lambda entry: entry[1] == CONTENTS_LABEL)
    handles, labels = zip(*entries)
    fig.legend(
        handles,
        labels,
        loc="upper center",
        ncol=len(labels),
        fontsize=7.5,
        columnspacing=1.2,
        handletextpad=0.5,
        frameon=False,
    )
    fig.tight_layout(rect=(0, 0, 1, 0.92))
    save_figure(fig, output_dir, "fig_hol_excess")


if __name__ == "__main__":
    run(draw, PHASES)
