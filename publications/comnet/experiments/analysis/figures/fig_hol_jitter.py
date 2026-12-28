import sys
from pathlib import Path

import matplotlib.pyplot as plt

sys.path.insert(0, str(Path(__file__).parent))
from rerun_data import HOL_ARMS, JITTER_PHASE, MissingData, run
from style import (
    TRANSPORT_COLORS,
    TRANSPORT_LABELS,
    TRANSPORT_MARKERS,
    apply_style,
    save_figure,
)

PHASES = (JITTER_PHASE,)
JITTERS_US = [0, 250, 1000, 4000, 16000]
NAMES = {
    "tcp": "TCP",
    "quic-ctl": "control-only",
    "quic-ptopic": "per-topic",
    "quic-ppub": "per-publish",
}
PANELS = [
    ("mean_ms", "(a)  Mean latency (ms)"),
    ("hold_ms", "(b)  Hold (ms)"),
    ("wait_ms", "(c)  Wait (ms)"),
]
SHIFT = 0.07


def case(data, config, jitter):
    name = f"{NAMES[config]} {jitter} us"
    if name not in data.get("hold_wait", {}):
        raise MissingData(
            f"phase {JITTER_PHASE} has no runs for {config} at {jitter} us of jitter"
        )
    return data["hold_wait"][name]


def plot_field(ax, data, field):
    drawn = [
        (config, style_key, [case(data, config, j)[field] for j in JITTERS_US])
        for config, style_key in HOL_ARMS
    ]
    drawn = [arm for arm in drawn if all(entry["n"] for entry in arm[2])]
    for position, (config, style_key, entries) in enumerate(drawn):
        medians = [entry["median"] for entry in entries]
        offset = (position - (len(drawn) - 1) / 2) * SHIFT
        print(f"  {field} {config} " + " ".join(f"{m:.2f}" for m in medians))
        ax.errorbar(
            [index + offset for index in range(len(JITTERS_US))],
            medians,
            yerr=[
                [entry["median"] - entry["min"] for entry in entries],
                [entry["max"] - entry["median"] for entry in entries],
            ],
            fmt=TRANSPORT_MARKERS[style_key] + "-",
            color=TRANSPORT_COLORS[style_key],
            label=TRANSPORT_LABELS[style_key],
            markersize=6,
            capsize=2.5,
            linewidth=1.4,
            elinewidth=1.0,
            markeredgecolor="white",
            markeredgewidth=0.7,
            zorder=3,
        )
    ax.set_xticks(range(len(JITTERS_US)))
    ax.set_xticklabels([f"{jitter / 1000:g}" for jitter in JITTERS_US])


def draw(data, output_dir: Path):
    apply_style()
    fig, axes = plt.subplots(1, 3, figsize=(7.0, 2.8))
    for ax, (field, title) in zip(axes, PANELS):
        plot_field(ax, data, field)
        ax.set_title(title, fontsize=9.5, loc="left")
        ax.set_xlabel("Publish jitter (ms)")
    for ax in axes[1:]:
        ax.set_ylim(0, 2.8)
    handles, labels = axes[0].get_legend_handles_labels()
    fig.legend(
        handles,
        labels,
        loc="upper center",
        ncol=4,
        fontsize=8,
        columnspacing=1.2,
        handletextpad=0.5,
        frameon=False,
    )
    fig.tight_layout(rect=(0, 0, 1, 0.92))
    save_figure(fig, output_dir, "fig_hol_jitter")


if __name__ == "__main__":
    run(draw, PHASES)
