import shutil
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import fig08_connection_latency
import fig09_throughput_vs_loss
import fig_emqx_mapping
import fig_hol_excess
import fig_hol_jitter
import fig_hol_qos1
import fig_payload_sweep
import fig_tcp_rto
import fig_transport_limits
from paper_data import MissingData, load, parse_args

FIGURES = [
    ("Figure_3", "fig08_connection_latency", fig08_connection_latency),
    ("Figure_4", "fig_hol_excess", fig_hol_excess),
    ("Figure_5", "fig_hol_qos1", fig_hol_qos1),
    ("Figure_6", "fig_payload_sweep", fig_payload_sweep),
    ("Figure_7", "fig_hol_jitter", fig_hol_jitter),
    ("Figure_8", "fig_tcp_rto", fig_tcp_rto),
    ("Figure_9", "fig_emqx_mapping", fig_emqx_mapping),
    ("Figure_10", "fig09_throughput_vs_loss", fig09_throughput_vs_loss),
    ("Figure_11", "fig_transport_limits", fig_transport_limits),
    ("Figure_12", "fig_model_collapse", fig_transport_limits),
]
DRAW = {
    "fig_transport_limits": fig_transport_limits.limit_sweep,
    "fig_model_collapse": fig_transport_limits.model_collapse,
}


def main():
    args = parse_args()
    phases = sorted({phase for _, _, module in FIGURES for phase in module.PHASES})
    try:
        data = load(args.results, phases, args.jobs)
    except MissingData as missing:
        sys.exit(f"{Path(sys.argv[0]).name}: {missing}")
    args.out.mkdir(parents=True, exist_ok=True)
    print(f"Results: {args.results}")
    print(f"Output:  {args.out}")
    waiting = []
    for figure, stem, module in FIGURES:
        print(f"{figure}: {stem}")
        try:
            DRAW.get(stem, module.draw)(data, args.out)
        except MissingData as missing:
            print(f"  waiting on data: {missing}")
            waiting.append(figure)
            continue
        shutil.copyfile(args.out / f"{stem}.pdf", args.out / f"{figure}.pdf")
    print(f"Waiting on data: {', '.join(waiting) or 'none'}")


if __name__ == "__main__":
    main()
