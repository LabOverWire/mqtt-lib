import argparse
import csv
import random
import sys
from pathlib import Path

LOSSES = [0, 1, 2, 5, 10]
SWEEP_CONFIGS = [
    "tcp",
    "tls",
    "quic-main",
    "quic-main-ppub",
    "quic-main-ptopic",
    "quic-ctl",
    "quic-ppub",
]
LEGACY_CONFIGS = ["tcp", "tls", "quic-main"]
HOL_CONFIGS = ["tcp", "quic-ctl", "quic-ptopic", "quic-ppub"]
QOS1_CONFIGS = ["tcp-q1", "tls-q1", "quic-main-q1"]
FIELDS = [
    "order",
    "phase",
    "mode",
    "config",
    "loss",
    "run",
    "workload",
    "router_probe",
    "broker_probe",
    "rate",
]
CAPPED_CONFIGS = ["quic-ppub", "quic-main-ppub", "quic-ctl"]
CAPPED_RATES = [1250, 2500, 5000, 10000, 20000]
PACED_RATES = [2500, 20000, 0]
CLEAN_RATES = [20000, 30000, 35000, 40000, 45000, 50000, 0]
PAYLOADS = [64, 256, 1024, 4096]
PAYLOAD_LOSSES = [0, 1, 5]
HOL_LOSSES = [0, 1, 2, 5]
HOL_SWEEP_LOSSES = [1, 5]
HOL_SWEEP_CELLS = [
    (2, 500),
    (4, 500),
    (16, 500),
    (32, 500),
    (8, 125),
    (8, 250),
    (8, 1000),
    (8, 2000),
]
RTO_FLOORS = ["default", "50"]
EMQX_ARMS = [
    "emqx-control",
    "emqx-substreams",
    "emqx-substreams-wildcard",
    "mqtt5-control",
    "mqtt5-pertopic",
]
EMQX_PACKET_ARMS = [*EMQX_ARMS, "mqtt5-pertopic-wildcard"]
EMQX_PACKET_LOSSES = [1, 2, 5]
METHOD_CONFIGS = ["tls", "quic-main"]
METHOD_MODES = ["legacy", "tbf", "single"]
INFLIGHT_WINDOWS = [64, 256, 1024]
INFLIGHT_LOSSES = [0, 1, 2]
STRATEGY_CONFIGS = {
    "control-only": "quic-ctl",
    "per-topic": "quic-ptopic",
    "per-publish": "quic-ppub",
}
LIMIT_TOPICS = [1, 2, 4, 8, 16]
LIMIT_STREAMS = [100, 250, 1000]
LIMIT_WINDOWS = [131072, 262144, 1048576]
CONN_CONFIGS = ["conn-tcp", "conn-tls", "conn-quic"]
CONN_DELAYS_MS = [0, 25, 50, 100, 200]
HOL_PACKET_CONFIGS = ["quic-ctl", "quic-ptopic", "quic-ppub"]
HOL_PACKET_RATES = [125, 500, 1000]
PAYLOAD_PACKET_REPEATS = {64: 1, 1024: 1, 4096: 5}
SWEEP_PACKET_CELLS = [
    (2, 500, 1),
    (4, 500, 1),
    (16, 500, 1),
    (32, 500, 1),
    (32, 500, 5),
    (8, 250, 1),
    (8, 500, 2),
    (8, 500, 5),
]
PUBLISH_JITTERS_US = [0, 250, 1000, 4000, 16000]
GRID_RATES = [31, 125, 500, 2000]
GRID_LOSSES = [1, 5]
GRID_EXCLUDED = [(4096, 2000)]
PARAM_PHASES = [
    "holref",
    "holsweep",
    "holrto",
    "holemqx",
    "holpayload",
    "holpackets",
    "payloadpackets",
    "sweeppackets",
    "holjitter",
    "emqxpackets",
    "holgrid",
    "tput",
    "tputmethod",
    "tputwindow",
    "limits",
    "connlat",
]
DEFAULT_RUNS = {
    "capped": 3,
    "paced": 2,
    "cleanrate": 3,
    "qos1": 5,
    "payload": 5,
    "holref": 5,
    "holsweep": 4,
    "holrto": 5,
    "holemqx": 5,
    "holpayload": 5,
    "holpackets": 3,
    "payloadpackets": 3,
    "sweeppackets": 3,
    "holjitter": 4,
    "emqxpackets": 4,
    "holgrid": 2,
    "tput": 5,
    "tputmethod": 5,
    "tputwindow": 5,
    "limits": 4,
    "connlat": 5,
}


EXTRA_FIELDS = {
    "payload": ["payload"],
    **{phase: ["payload", "params"] for phase in PARAM_PHASES},
}


def row(
    phase,
    mode,
    config,
    loss,
    run,
    workload="tput",
    router_probe=0,
    broker_probe=0,
    rate=0,
):
    return {
        "phase": phase,
        "mode": mode,
        "config": config,
        "loss": loss,
        "run": run,
        "workload": workload,
        "router_probe": router_probe,
        "broker_probe": broker_probe,
        "rate": rate,
    }


def calibration(phase):
    mode_runs = {"calib": ["legacy-calib", "single"], "calib-direct": ["single"]}[phase]
    return [
        row(phase, mode, config, 0, run)
        for run in (1, 2, 3)
        for mode in mode_runs
        for config in LEGACY_CONFIGS
    ]


def accuracy(rng):
    rows = [
        row("accuracy", "single", config, loss, 1, router_probe=1)
        for loss in (1, 5, 10)
        for config in SWEEP_CONFIGS
    ]
    rows += [
        row("accuracy", "legacy", config, 10, 1, broker_probe=1)
        for config in LEGACY_CONFIGS
    ]
    rng.shuffle(rows)
    return rows


def main_sweep(rng):
    rows = []
    for run in range(1, 6):
        losses = LOSSES[:]
        rng.shuffle(losses)
        for loss in losses:
            block = [
                row("main", mode, config, loss, run, router_probe=int(run == 1))
                for mode in ("single", "router")
                for config in SWEEP_CONFIGS
            ]
            if run <= 3 and loss > 0:
                block += [
                    row("main", "legacy", config, loss, run)
                    for config in LEGACY_CONFIGS
                ]
            rng.shuffle(block)
            rows += block
    return rows


def router_check(rng):
    rows = [
        row("routercheck", "router", config, loss, 1, router_probe=1)
        for loss in (0, 1)
        for config in LEGACY_CONFIGS
    ]
    rng.shuffle(rows)
    return rows


def capped(rng, runs):
    rows = []
    for run in range(1, runs + 1):
        block = [
            row("capped", "router", config, loss, run, rate=rate)
            for config in CAPPED_CONFIGS
            for loss in (0, 1)
            for rate in CAPPED_RATES
        ]
        block += [
            row("capped", "router", config, loss, run, rate=0)
            for config in CAPPED_CONFIGS
            for loss in (0, 1)
        ]
        rng.shuffle(block)
        rows += block
    return rows


def paced(rng, runs):
    rows = []
    for run in range(1, runs + 1):
        block = [
            row("paced", "router", config, loss, run, rate=rate)
            for config in LEGACY_CONFIGS
            for loss in (1, 10)
            for rate in PACED_RATES
        ]
        rng.shuffle(block)
        rows += block
    return rows


def cleanrate(rng, runs):
    rows = []
    for run in range(1, runs + 1):
        block = [
            row("cleanrate", "router", config, 0, run, rate=rate)
            for config in LEGACY_CONFIGS
            for rate in CLEAN_RATES
        ]
        rng.shuffle(block)
        rows += block
    return rows


def buildcheck(phase, block, rng):
    rows = [
        row(phase, "router", config, 10, block, rate=0) for config in LEGACY_CONFIGS
    ]
    rng.shuffle(rows)
    return rows


def crosscheck(rng):
    rows = []
    for run in (1, 2, 3):
        block = [
            row("crosscheck", "tbf", config, loss, run, broker_probe=int(run == 3))
            for loss in (0, 1, 5, 10)
            for config in LEGACY_CONFIGS
        ]
        rng.shuffle(block)
        rows += block
    return rows


def hol(rng):
    rows = []
    for run in range(1, 6):
        block = [
            row("hol", "single", config, loss, run, workload="hol")
            for loss in (0, 5)
            for config in HOL_CONFIGS
        ]
        rng.shuffle(block)
        rows += block
    return rows


def qos1(rng, runs):
    rows = []
    for run in range(1, runs + 1):
        losses = LOSSES[:]
        rng.shuffle(losses)
        for loss in losses:
            block = [
                row("qos1", "router", config, loss, run)
                for config in LEGACY_CONFIGS + QOS1_CONFIGS
            ]
            rng.shuffle(block)
            rows += block
    return rows


def payload(rng, runs):
    rows = []
    for run in range(1, runs + 1):
        block = [
            {
                **row("payload", "single", config, loss, run, workload="hol"),
                "payload": size,
            }
            for size in PAYLOADS
            for loss in PAYLOAD_LOSSES
            for config in HOL_CONFIGS
        ]
        rng.shuffle(block)
        rows += block
    return rows


def cell(mode, config, loss, workload="tput", payload="", **params):
    return {
        "mode": mode,
        "config": config,
        "loss": loss,
        "workload": workload,
        "payload": payload,
        "params": ";".join(f"{key}={value}" for key, value in params.items()),
    }


def randomized(phase, cells, rng, runs, repeats=None):
    repeats = repeats or {}
    rows = []
    for block_index in range(runs):
        block = [
            {
                **row(phase, entry["mode"], entry["config"], entry["loss"], run),
                "workload": entry["workload"],
                "payload": entry["payload"],
                "params": entry["params"],
            }
            for entry in cells
            for count in [repeats.get(entry["payload"], 1)]
            for run in range(block_index * count + 1, (block_index + 1) * count + 1)
        ]
        rng.shuffle(block)
        rows += block
    return rows


def holref_cells():
    return [
        cell("router", config, loss, "hol", qos=qos)
        for qos in (0, 1)
        for loss in HOL_LOSSES
        for config in HOL_CONFIGS
    ]


def holsweep_cells():
    return [
        cell("router", config, loss, "hol", topics=topics, holrate=rate)
        for topics, rate in HOL_SWEEP_CELLS
        for loss in HOL_SWEEP_LOSSES
        for config in HOL_CONFIGS
    ]


def holrto_cells():
    return [
        cell("router", "tcp", loss, "hol", rto=floor)
        for loss in HOL_SWEEP_LOSSES
        for floor in RTO_FLOORS
    ]


def holemqx_cells():
    return [
        cell("router", arm, loss, "hol") for loss in HOL_LOSSES for arm in EMQX_ARMS
    ]


def holpayload_cells():
    return [
        cell("router", config, loss, "hol", payload=size)
        for size in PAYLOADS
        for loss in PAYLOAD_LOSSES
        for config in HOL_CONFIGS
    ]


def holpackets_cells():
    return [
        cell("router", config, 1, "hol", topics=8, holrate=rate)
        for rate in HOL_PACKET_RATES
        for config in HOL_PACKET_CONFIGS
    ]


def payloadpackets_cells():
    return [
        cell("router", "quic-ptopic", 1, "hol", payload=size)
        for size in PAYLOAD_PACKET_REPEATS
    ]


def sweeppackets_cells():
    return [
        cell("router", "quic-ptopic", loss, "hol", topics=topics, holrate=rate)
        for topics, rate, loss in SWEEP_PACKET_CELLS
    ]


def holjitter_cells():
    return [
        cell("router", config, 1, "hol", jitter=jitter)
        for jitter in PUBLISH_JITTERS_US
        for config in HOL_CONFIGS
    ]


def emqxpackets_cells():
    return [
        cell("router", arm, loss, "hol")
        for loss in EMQX_PACKET_LOSSES
        for arm in EMQX_PACKET_ARMS
    ]


def holgrid_cells():
    return [
        cell("router", config, loss, "hol", payload=size, holrate=rate)
        for size in PAYLOADS
        for rate in GRID_RATES
        if (size, rate) not in GRID_EXCLUDED
        for loss in GRID_LOSSES
        for config in HOL_PACKET_CONFIGS
    ]


def tput_cells():
    return [cell("router", config, loss) for loss in LOSSES for config in SWEEP_CONFIGS]


def tputmethod_cells():
    return [
        cell(mode, config, loss)
        for mode in METHOD_MODES
        for loss in LOSSES
        for config in METHOD_CONFIGS
    ]


def tputwindow_cells():
    cells = [
        cell("router", config, loss, qos=1, inflight=window)
        for window in INFLIGHT_WINDOWS
        for loss in INFLIGHT_LOSSES
        for config in LEGACY_CONFIGS
    ]
    cells += [
        cell("router", config, loss, qos=0, inflight=INFLIGHT_WINDOWS[0])
        for loss in INFLIGHT_LOSSES
        for config in LEGACY_CONFIGS
    ]
    return cells


def limit_throughput(strategy, topics, loss, delay=25, streams=None, window=None):
    params = {"topics": topics}
    if streams is not None:
        params["streams"] = streams
    if window is not None:
        params["window"] = window
    params["delay"] = delay
    return cell("router", STRATEGY_CONFIGS[strategy], loss, "tput1c", **params)


def limit_hol(strategy, streams):
    return cell(
        "router",
        STRATEGY_CONFIGS[strategy],
        5,
        "hol",
        topics=8,
        streams=streams,
        delay=25,
        holrate=2000,
    )


def limits_cells():
    cells = [
        limit_throughput(strategy, topics, 2)
        for strategy in STRATEGY_CONFIGS
        for topics in LIMIT_TOPICS
    ]
    cells += [
        limit_throughput("per-publish", 8, 2, streams=streams)
        for streams in (25, 100, 250, 1000)
    ]
    cells += [
        limit_throughput(strategy, 8, 2, streams=streams)
        for strategy in ("control-only", "per-topic")
        for streams in (100, 1000)
    ]
    cells += [
        limit_throughput(strategy, 8, 2, delay=delay, streams=100)
        for strategy in STRATEGY_CONFIGS
        for delay in (10, 50)
    ]
    cells += [limit_hol("per-publish", streams) for streams in (100, 1000)]
    for window in LIMIT_WINDOWS:
        cells += [
            limit_throughput("control-only", 8, 2, window=window),
            limit_throughput("per-topic", 1, 2, window=window),
            limit_throughput("per-topic", 8, 2, window=window),
        ]
    cells += [
        limit_throughput("control-only", 8, 0, window=262144),
        limit_throughput("per-topic", 8, 0, window=262144),
        limit_throughput("control-only", 8, 0, window=1048576),
    ]
    for streams in LIMIT_STREAMS:
        for strategy in STRATEGY_CONFIGS:
            cells += [
                limit_throughput(strategy, 8, 2, streams=streams),
                limit_hol(strategy, streams),
            ]
    unique = []
    for entry in cells:
        if entry not in unique:
            unique.append(entry)
    return unique


def connlat_cells():
    return [
        cell("router", config, 0, "conn", delay=delay)
        for delay in CONN_DELAYS_MS
        for config in CONN_CONFIGS
    ]


PARAM_CELLS = {
    "holref": holref_cells,
    "holsweep": holsweep_cells,
    "holrto": holrto_cells,
    "holemqx": holemqx_cells,
    "holpayload": holpayload_cells,
    "holpackets": holpackets_cells,
    "payloadpackets": payloadpackets_cells,
    "sweeppackets": sweeppackets_cells,
    "holjitter": holjitter_cells,
    "emqxpackets": emqxpackets_cells,
    "holgrid": holgrid_cells,
    "tput": tput_cells,
    "tputmethod": tputmethod_cells,
    "tputwindow": tputwindow_cells,
    "limits": limits_cells,
    "connlat": connlat_cells,
}


PHASE_REPEATS = {"payloadpackets": PAYLOAD_PACKET_REPEATS}


def default_runs(phase):
    return DEFAULT_RUNS.get(phase, 15)


def build(phase, group, block, runs=None):
    if runs is None:
        runs = default_runs(phase)
    rng = random.Random(f"03e-{phase}-g{group}-b{block}")
    builders = {
        "calib": lambda: calibration("calib"),
        "calib-direct": lambda: calibration("calib-direct"),
        "accuracy": lambda: accuracy(rng),
        "main": lambda: main_sweep(rng),
        "crosscheck": lambda: crosscheck(rng),
        "routercheck": lambda: router_check(rng),
        "capped": lambda: capped(rng, runs),
        "paced": lambda: paced(rng, runs),
        "cleanrate": lambda: cleanrate(rng, runs),
        "hol": lambda: hol(rng),
        "bcfleet": lambda: buildcheck("bcfleet", block, rng),
        "bclater": lambda: buildcheck("bclater", block, rng),
        "qos1": lambda: qos1(rng, runs),
        "payload": lambda: payload(rng, runs),
    }
    for name, cells in PARAM_CELLS.items():
        builders[name] = lambda name=name, cells=cells: randomized(
            name, cells(), rng, runs, PHASE_REPEATS.get(name)
        )
    rows = builders[phase]()
    for index, entry in enumerate(rows, start=1):
        entry["order"] = index
    return rows


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--group", type=int, required=True)
    parser.add_argument(
        "--phase",
        required=True,
        choices=[
            "calib",
            "calib-direct",
            "accuracy",
            "routercheck",
            "main",
            "crosscheck",
            "hol",
            "capped",
            "paced",
            "cleanrate",
            "bcfleet",
            "bclater",
            "qos1",
            "payload",
            *PARAM_PHASES,
        ],
    )
    parser.add_argument("--block", type=int, default=1)
    parser.add_argument("--runs", type=int)
    parser.add_argument("--default-runs", action="store_true")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    if args.default_runs:
        print(default_runs(args.phase))
        return
    if args.out is None:
        parser.error("--out is required")
    if args.out.exists():
        print(f"plan exists, keeping it: {args.out}", file=sys.stderr)
        return
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with open(args.out, "w", newline="") as handle:
        fields = FIELDS + EXTRA_FIELDS.get(args.phase, [])
        writer = csv.DictWriter(handle, fieldnames=fields, lineterminator="\n")
        writer.writeheader()
        writer.writerows(build(args.phase, args.group, args.block, args.runs))
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
