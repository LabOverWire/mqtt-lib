import sys
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
from revision_runs import RESULTS, cell_runs
from strip_panels import strip_panel
from style import (
    TRANSPORT_COLORS,
    TRANSPORT_LABELS,
    TRANSPORT_MARKERS,
    apply_style,
    save_figure,
)

SIZES = [64, 256, 1024, 4096]
SIZE_TITLES = [
    "64 B (2000 msg/s)",
    "256 B (500 msg/s)",
    "1 KB (125 msg/s)",
    "4 KB (31 msg/s)",
]
SIZE_TICKS = ["64 B", "256 B", "1 KB", "4 KB"]
LOSSES = [1, 5]
ARMS = [
    ("tcp", "tcp"),
    ("quic-ctl", "quic-control"),
    ("quic-ptopic", "quic-pertopic"),
    ("quic-ppub", "quic-perpub"),
]
OVERLOAD_SHARE = 0.95


def main(output_dir: Path):
    apply_style()
    cells = cell_runs(
        [RESULTS / f"03j_payload_g{g}" for g in (1, 2, 3)], with_order=True
    )
    fig = plt.figure(figsize=(7.2, 5.0))
    grid = fig.add_gridspec(3, 4, height_ratios=[1, 1, 0.85])

    for row, loss in enumerate(LOSSES):
        for col, size in enumerate(SIZES):
            ax = fig.add_subplot(grid[row, col])
            arms = []
            for arm, style_key in ARMS:
                runs = cells[f"payload_single_{arm}_p{size}_loss{loss}pct"]
                arms.append(
                    (
                        TRANSPORT_LABELS[style_key],
                        TRANSPORT_COLORS[style_key],
                        TRANSPORT_MARKERS[style_key],
                        [r["p99"] for r in runs],
                        [r["delivered"] < OVERLOAD_SHARE for r in runs],
                    )
                )
            medians = strip_panel(ax, arms, show_labels=col == 0)
            print(f"  {size:5d}B {loss}% " + " ".join(f"{m:.1f}" for m in medians))
            if row == 0:
                ax.set_title(SIZE_TITLES[col], fontsize=9)
            if col == 0:
                ax.set_ylabel(f"({'ab'[row]}) {loss}% loss", fontsize=10)
            if row == 1 and col == 1:
                ax.set_xlabel("Mean per-topic p99 per run (ms)", fontsize=10, x=1.1)

    ax = fig.add_subplot(grid[2, :])
    x = np.arange(len(SIZES))
    width = 0.34
    for offset, loss, alpha in (
        (-width / 2 - 0.01, 1, 0.5),
        (width / 2 + 0.01, 5, 1.0),
    ):
        shares = [
            100
            * float(
                np.median(
                    [
                        r["ooo"]
                        for r in cells[
                            f"payload_single_quic-ppub_p{size}_loss{loss}pct"
                        ]
                    ]
                )
            )
            for size in SIZES
        ]
        print(f"  quic-ppub {loss}% out of order {['%.2f' % s for s in shares]}")
        bars = ax.bar(
            x + offset,
            shares,
            width,
            color=TRANSPORT_COLORS["quic-perpub"],
            alpha=alpha,
            label=f"{loss}% loss",
        )
        ax.bar_label(
            bars,
            labels=[f"{s:.1f}" if s >= 0.05 else "0" for s in shares],
            fontsize=7.5,
            padding=1,
        )
    ax.set_xticks(x)
    ax.set_xticklabels(SIZE_TICKS)
    ax.set_ylabel("(c) Per-publish\nout of order (%)", fontsize=10)
    ax.set_ylim(0, 40)
    ax.grid(axis="x", visible=False)
    ax.legend(loc="upper right", framealpha=0.9, ncols=2)
    fig.tight_layout()
    save_figure(fig, output_dir, "fig_payload_sweep")


if __name__ == "__main__":
    out = (
        Path(sys.argv[1])
        if len(sys.argv) > 1
        else Path(__file__).resolve().parent / "output"
    )
    out.mkdir(parents=True, exist_ok=True)
    main(out)
