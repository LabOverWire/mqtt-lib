import sys
from pathlib import Path

import matplotlib.pyplot as plt

sys.path.insert(0, str(Path(__file__).parent))
from rerun_data import HOL_ARMS, find, run, values
from strip_panels import strip_panel
from style import (
    TRANSPORT_COLORS,
    TRANSPORT_LABELS,
    TRANSPORT_MARKERS,
    apply_style,
    save_figure,
)

PHASES = ("holref",)
LOSSES = [1, 2, 5]
ROWS = [("(a) QoS 0", 0), ("(b) QoS 1", 1)]


def draw(data, output_dir: Path):
    apply_style()
    fig, axes = plt.subplots(2, 3, figsize=(7.2, 3.5))
    for row, (row_label, qos) in enumerate(ROWS):
        for col, loss in enumerate(LOSSES):
            ax = axes[row][col]
            arms = [
                (
                    TRANSPORT_LABELS[style_key],
                    TRANSPORT_COLORS[style_key],
                    TRANSPORT_MARKERS[style_key],
                    values(find(data, "holref", config, loss, qos=qos), "p99_ms"),
                    None,
                )
                for config, style_key in HOL_ARMS
            ]
            medians = strip_panel(ax, arms, show_labels=col == 0)
            print(f"  {row_label} {loss}% " + " ".join(f"{m:.1f}" for m in medians))
            if row == 0:
                ax.set_title(f"{loss}% loss", fontsize=10)
        axes[row][0].set_ylabel(row_label, fontsize=10)
    axes[1][1].set_xlabel("Mean per-topic p99 per run (ms)", fontsize=10)
    fig.tight_layout()
    save_figure(fig, output_dir, "fig_hol_qos1")


if __name__ == "__main__":
    run(draw, PHASES)
