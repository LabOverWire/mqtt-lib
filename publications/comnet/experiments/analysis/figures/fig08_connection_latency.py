import sys
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np
from matplotlib.ticker import FixedLocator, FuncFormatter, NullLocator

sys.path.insert(0, str(Path(__file__).parent))
from rerun_data import find, run
from style import (
    CONN_TRANSPORT_COLORS,
    CONN_TRANSPORT_LABELS,
    CONN_TRANSPORT_ORDER,
    apply_style,
    save_figure,
)

PHASES = ("connlat",)
DELAYS_MS = [0, 25, 50, 100, 200]
DELAY_LABELS = ["0ms", "25ms", "50ms", "100ms", "200ms"]
Y_TICKS_MS = [0.5, 1, 2, 5, 10, 20, 50, 100, 200, 500]


def draw(data, output_dir: Path):
    apply_style()
    fig, ax = plt.subplots(figsize=(7, 4.5))

    bar_width = 0.22
    group_positions = np.arange(len(DELAYS_MS))

    for tidx, transport in enumerate(CONN_TRANSPORT_ORDER):
        summaries = [
            find(data, "connlat", f"conn-{transport}", 0, delay=delay)["summary"]
            for delay in DELAYS_MS
        ]
        p50_medians = [s["p50_ms"]["median"] for s in summaries]
        p95_tops = [
            max(0, s["p95_ms"]["median"] - s["p50_ms"]["median"]) for s in summaries
        ]
        print(f"  {transport} p50 " + " ".join(f"{m:.2f}" for m in p50_medians))
        offset = (tidx - (len(CONN_TRANSPORT_ORDER) - 1) / 2) * bar_width
        ax.bar(
            group_positions + offset,
            p50_medians,
            bar_width,
            yerr=[[0] * len(DELAYS_MS), p95_tops],
            capsize=3,
            color=CONN_TRANSPORT_COLORS[transport],
            label=CONN_TRANSPORT_LABELS[transport],
            edgecolor="white",
            linewidth=0.5,
        )

    ax.set_xlabel("Emulated Path Delay (ms)")
    ax.set_ylabel("Connect Latency (ms)")
    ax.set_yscale("log")
    ax.yaxis.set_major_locator(FixedLocator(Y_TICKS_MS))
    ax.yaxis.set_minor_locator(NullLocator())
    ax.yaxis.set_major_formatter(FuncFormatter(lambda value, _: f"{value:g}"))
    ax.set_ylim(Y_TICKS_MS[0], 800)
    ax.set_title("Connection Setup Latency vs. Network Delay")
    ax.set_xticks(group_positions)
    ax.set_xticklabels(DELAY_LABELS)
    ax.legend(loc="upper left", framealpha=0.9)

    fig.tight_layout()
    save_figure(fig, output_dir, "fig08_connection_latency")


if __name__ == "__main__":
    run(draw, PHASES)
