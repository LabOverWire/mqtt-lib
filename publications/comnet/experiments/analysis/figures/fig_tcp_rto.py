import csv
import re
import sys
from pathlib import Path

import matplotlib.pyplot as plt
import numpy as np

sys.path.insert(0, str(Path(__file__).parent))
from revision_runs import RESULTS, band, run_summary
from style import TRANSPORT_COLORS, apply_style, save_figure

RTO_DIR = RESULTS / "02h_hol_tail"
QUIC_REFERENCE = RESULTS / "02i_emqx_stream_mapping"
FLOORS = [
    ("rtodefault", "200 ms floor (default)", "#0072B2", "o"),
    ("rto50", "50 ms floor", "#56B4E9", "D"),
]
RUN_RE = re.compile(r"(tcp_(rto\w+)_loss(\d+)pct)_run(\d+)\.json")


def host_timeouts(tcp_info_csv: Path) -> int:
    with tcp_info_csv.open() as f:
        counters = [
            int(r["tcp_timeouts"]) for r in csv.DictReader(f) if r["tcp_timeouts"]
        ]
    return counters[-1] - counters[0]


def load_runs() -> dict:
    runs = {}
    for path in sorted(RTO_DIR.glob("tcp_*_run*.json")):
        match = RUN_RE.fullmatch(path.name)
        if not match:
            continue
        timeouts = host_timeouts(
            path.with_name(path.name.replace(".json", "_tcp_info.csv"))
        )
        runs.setdefault((match.group(2), int(match.group(3))), []).append(
            {"p99": run_summary(path)["p99"], "timeouts": timeouts}
        )
    return runs


def main(output_dir: Path):
    apply_style()
    runs = load_runs()
    quic = [
        run_summary(p)["p99"]
        for p in sorted(QUIC_REFERENCE.glob("mqtt5-control_loss5pct_run*.json"))
    ]
    quic_median = float(np.median(quic))
    fig, (ax_a, ax_b) = plt.subplots(2, 1, figsize=(5, 6.8))
    rng = np.random.default_rng(1)

    for li, loss in enumerate((1, 5)):
        for fi, (floor, label, color, marker) in enumerate(FLOORS):
            values = [r["p99"] for r in runs[(floor, loss)]]
            median, _, _ = band(values)
            print(
                f"  {floor:10s} {loss}% p99 median {median:.1f} max {max(values):.1f} n={len(values)}"
            )
            center = li * 2.5 + fi
            jitter = rng.uniform(-0.18, 0.18, len(values))
            ax_a.scatter(
                center + jitter,
                values,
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
        values = runs[(floor, 5)]
        offset = -0.12 if floor == "rtodefault" else 0.12
        ax_b.scatter(
            [r["timeouts"] + offset for r in values],
            [r["p99"] for r in values],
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
    out = (
        Path(sys.argv[1])
        if len(sys.argv) > 1
        else Path(__file__).resolve().parent / "output"
    )
    out.mkdir(parents=True, exist_ok=True)
    main(out)
