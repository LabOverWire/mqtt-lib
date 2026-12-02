import sys
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
from rerun_data import find, good_runs, run, values
from style import TRANSPORT_COLORS, apply_style, save_figure

PHASES = ("holrto", "holref")
FLOORS = [
    ("default", "200 ms floor (default)", "#0072B2", "o"),
    ("50", "50 ms floor", "#56B4E9", "D"),
]


def floor_runs(data, floor, loss):
    return [
        r
        for r in good_runs(find(data, "holrto", "tcp", loss, rto=floor))
        if "tcp_info" in r
    ]


def draw(data, output_dir: Path):
    apply_style()
    quic_median = float(
        np.median(values(find(data, "holref", "quic-ctl", 5, qos=0), "p99_ms"))
    )
    fig, (ax_a, ax_b) = plt.subplots(2, 1, figsize=(5, 6.8))
    rng = np.random.default_rng(1)

    for li, loss in enumerate((1, 5)):
        for fi, (floor, label, color, marker) in enumerate(FLOORS):
            p99 = values(find(data, "holrto", "tcp", loss, rto=floor), "p99_ms")
            median = float(np.median(p99))
            print(
                f"  rto {floor:8s} {loss}% p99 median {median:.1f} max {max(p99):.1f} n={len(p99)}"
            )
            center = li * 2.5 + fi
            jitter = rng.uniform(-0.18, 0.18, len(p99))
            ax_a.scatter(
                center + jitter,
                p99,
                s=22,
                color=color,
                marker=marker,
                alpha=0.75,
                edgecolor="white",
                linewidth=0.5,
                zorder=3,
                label=label if li == 0 else None,
            )
            ax_a.hlines(
                median,
                center - 0.3,
                center + 0.3,
                color="black",
                linewidth=1.6,
                zorder=4,
            )
    ax_a.axhline(
        quic_median,
        color=TRANSPORT_COLORS["quic-control"],
        linestyle=":",
        linewidth=1.4,
        label="QUIC control-only, 5%",
        zorder=2,
    )
    print(f"  quic control-only 5% median {quic_median:.1f}")
    ax_a.set_xticks([0.5, 3.0])
    ax_a.set_xticklabels(["1% loss", "5% loss"])
    ax_a.set_yscale("log")
    ax_a.set_yticks([50, 100, 200, 500, 1000])
    ax_a.set_yticklabels(["50", "100", "200", "500", "1000"])
    ax_a.set_ylabel("Mean per-topic p99 (ms)")
    ax_a.set_title("(a) TCP tail per run", fontsize=10)
    ax_a.legend(loc="upper left", framealpha=0.9)

    for floor, label, color, marker in FLOORS:
        sampled = floor_runs(data, floor, 5)
        offset = -0.12 if floor == "default" else 0.12
        ax_b.scatter(
            [r["tcp_info"]["host_timeouts"] + offset for r in sampled],
            [r["p99_ms"] for r in sampled],
            s=28,
            color=color,
            marker=marker,
            alpha=0.8,
            edgecolor="white",
            linewidth=0.5,
            label=label,
            zorder=3,
        )
    ax_b.set_xlabel("Retransmission timeouts on the broker host")
    ax_b.set_ylabel("Mean per-topic p99 (ms)")
    ax_b.set_title("(b) 5% loss: tail against timeouts", fontsize=10)
    ax_b.set_ylim(bottom=0)
    ax_b.legend(loc="upper left", framealpha=0.9)
    fig.tight_layout()
    save_figure(fig, output_dir, "fig_tcp_rto")


if __name__ == "__main__":
    run(draw, PHASES)
