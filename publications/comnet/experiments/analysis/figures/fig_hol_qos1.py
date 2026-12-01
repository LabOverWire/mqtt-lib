import sys
from pathlib import Path

import matplotlib.pyplot as plt

sys.path.insert(0, str(Path(__file__).parent))
from fig_hol_tail_vs_loss import run_avgp99
from revision_runs import RESULTS, cell_runs
from strip_panels import strip_panel
from style import (
    TRANSPORT_COLORS,
    TRANSPORT_LABELS,
    TRANSPORT_MARKERS,
    TRANSPORT_ORDER,
    apply_style,
    save_figure,
)

LOSSES = [1, 2, 5]


def main(output_dir: Path):
    apply_style()
    cells = cell_runs([RESULTS / "02f_hol_qos1"])
    rows = [
        ("(a) QoS 0", lambda t, loss: run_avgp99(t, loss)),
        (
            "(b) QoS 1",
            lambda t, loss: [r["p99"] for r in cells[f"{t}_qos1_loss{loss}pct"]],
        ),
    ]
    fig, axes = plt.subplots(2, 3, figsize=(7.2, 3.5))
    for row, (row_label, values) in enumerate(rows):
        for col, loss in enumerate(LOSSES):
            ax = axes[row][col]
            arms = [
                (
                    TRANSPORT_LABELS[t],
                    TRANSPORT_COLORS[t],
                    TRANSPORT_MARKERS[t],
                    values(t, loss),
                    None,
                )
                for t in TRANSPORT_ORDER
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
    out = (
        Path(sys.argv[1])
        if len(sys.argv) > 1
        else Path(__file__).resolve().parent / "output"
    )
    out.mkdir(parents=True, exist_ok=True)
    main(out)
