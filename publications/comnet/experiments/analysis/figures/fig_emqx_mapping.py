import sys
from pathlib import Path

import matplotlib.pyplot as plt

sys.path.insert(0, str(Path(__file__).parent))
from rerun_data import find, run, values
from strip_panels import strip_panel
from style import apply_style, save_figure

PHASES = ("holemqx",)
LOSSES = [1, 2, 5]
ARMS = [
    ("emqx-control", "EMQX, control stream", "#7F7F7F", "s"),
    ("emqx-substreams-wildcard", "EMQX, one wildcard stream", "#CC79A7", "v"),
    ("emqx-substreams", "EMQX, stream per topic", "#56B4E9", "^"),
    ("mqtt5-control", "mqtt5, control-only", "#E69F00", "s"),
    ("mqtt5-pertopic", "mqtt5, per-topic", "#009E73", "^"),
]


def draw(data, output_dir: Path):
    apply_style()
    fig, axes = plt.subplots(1, 3, figsize=(7.2, 2.3))
    for col, loss in enumerate(LOSSES):
        arms = [
            (
                label,
                color,
                marker,
                values(find(data, "holemqx", arm, loss), "p99_ms"),
                None,
            )
            for arm, label, color, marker in ARMS
        ]
        medians = strip_panel(axes[col], arms, show_labels=col == 0)
        print(f"  {loss}% " + " ".join(f"{m:.1f}" for m in medians))
        axes[col].set_title(f"{loss}% loss", fontsize=10)
    axes[1].set_xlabel("Mean per-topic p99 per run (ms)", fontsize=10)
    fig.tight_layout()
    save_figure(fig, output_dir, "fig_emqx_mapping")


if __name__ == "__main__":
    run(draw, PHASES)
