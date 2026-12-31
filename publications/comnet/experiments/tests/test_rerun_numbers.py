import csv
import importlib
import json
import subprocess
import sys
from pathlib import Path

import pytest

EXPERIMENTS = Path(__file__).resolve().parent.parent
ANALYSIS = EXPERIMENTS / "analysis"
SMOKE = EXPERIMENTS / "results-revision" / "smoke-rerun"
sys.path.insert(0, str(ANALYSIS))

rerun_numbers = importlib.import_module("rerun_numbers")
rerun_consistency = importlib.import_module("rerun_consistency")

PARAM_HEADER = [
    "label",
    "phase",
    "mode",
    "config",
    "loss",
    "run",
    "workload",
    "rate",
    "payload",
    "params",
]
OLD_HEADER = ["label", "phase", "mode", "config", "loss", "run", "workload"]
TOPICS = 2
RATE = 4
WARMUP_S = 5
LATENCY_US = 26_000
T0 = 1_800_000_000_000_000_000


def tag(params):
    return "".join(f"_{pair.replace('=', '')}" for pair in params.split(";") if pair)


class Fixture:
    def __init__(self, root):
        self.root = root
        self.manifests = {}

    def record(self, directory, header, row):
        path = self.root / directory
        path.mkdir(parents=True, exist_ok=True)
        self.manifests.setdefault((directory, tuple(header)), []).append(row)
        return path

    def label(self, phase, mode, config, loss, run, params="", payload=""):
        size = f"_p{payload}" if payload else ""
        return f"{phase}_{mode}_{config}{tag(params)}{size}_loss{loss}pct_run{run}"

    def hol(self, directory, phase, config, loss, run, p99_ms, params="", payload=""):
        label = self.label(phase, "router", config, loss, run, params, payload)
        path = self.record(
            directory,
            PARAM_HEADER,
            [label, phase, "router", config, loss, run, "hol", 0, payload, params],
        )
        topics = [
            {
                "topic": f"bench/hol/{index}",
                "messages": 100,
                "p50_us": value * 500,
                "p99_us": value * 1000,
            }
            for index, value in enumerate(p99_ms)
        ]
        document = {
            "config": {
                "rate": RATE,
                "warmup_secs": WARMUP_S,
                "topics": TOPICS,
                "qos": 0,
                "payload_size": int(payload or 256),
            },
            "results": {"topics": topics, "measured_rate": RATE * 0.75},
        }
        (path / f"{label}.json").write_text(json.dumps(document))
        return path, label

    def messages(self, path, label, swaps):
        rows = []
        for topic in range(TOPICS):
            order = list(range(20))
            for first, second in swaps.get(topic, []):
                order[first], order[second] = order[second], order[first]
            for position, seq in enumerate(order):
                publish = T0 + seq * 1_000_000_000
                receive = T0 + position * 1_000_000_000 + topic + LATENCY_US * 1000
                rows.append([topic, seq, publish, receive, LATENCY_US, 0, 0])
        with open(path / f"{label}_messages.csv", "w", newline="") as handle:
            writer = csv.writer(handle, lineterminator="\n")
            writer.writerow(
                [
                    "topic_idx",
                    "seq",
                    "publish_ns",
                    "receive_ns",
                    "latency_us",
                    "stream_id",
                    "conn_idx",
                ]
            )
            writer.writerows(rows)

    def throughput(
        self,
        directory,
        phase,
        config,
        loss,
        run,
        delivered,
        offered,
        params="",
        old=False,
        rate=0,
    ):
        label = self.label(phase, "router", config, loss, run, params)
        row = [label, phase, "router", config, loss, run, "tput"]
        header = OLD_HEADER if old else PARAM_HEADER
        path = self.record(directory, header, row if old else row + [rate, "", params])
        subscriber = {
            "config": {"subscribers": 8, "qos": 0},
            "results": {"throughput_avg": delivered},
        }
        publisher = {
            "config": {"rate": rate},
            "results": {
                "offered_rate": offered,
                "published": offered * 60,
                "elapsed_secs": 60,
            },
        }
        (path / f"{label}.json").write_text(json.dumps(subscriber))
        (path / f"{label}_pub.json").write_text(json.dumps(publisher))
        return path, label

    def connection(self, directory, config, run, p50_us, p95_us):
        label = self.label("connlat", "router", config, 0, run, "delay=25")
        path = self.record(
            directory,
            PARAM_HEADER,
            [label, "connlat", "router", config, 0, run, "conn", 0, "", "delay=25"],
        )
        results = {
            "p50_connect_us": p50_us,
            "p95_connect_us": p95_us,
            "p99_connect_us": p95_us,
            "connections_per_sec": 19.0,
            "failed": 0,
        }
        (path / f"{label}.json").write_text(json.dumps({"results": results}))

    def finish(self):
        for (directory, header), rows in self.manifests.items():
            with open(
                self.root / directory / "manifest.csv", "w", newline=""
            ) as handle:
                writer = csv.writer(handle, lineterminator="\n")
                writer.writerow(header)
                writer.writerows(rows)


@pytest.fixture(scope="module")
def synthetic(tmp_path_factory):
    root = tmp_path_factory.mktemp("results")
    fixture = Fixture(root)
    arms = {
        "tcp": [(40, 80), (41, 81), (42, 82)],
        "quic-ctl": [(10, 12), (11, 13), (12, 14)],
    }
    for config, runs in arms.items():
        for index, p99 in enumerate(runs):
            directory = "02j_holref_g1" if index < 2 else "02j_holref_g2"
            run = index + 1 if index < 2 else 1
            path, label = fixture.hol(directory, "holref", config, 1, run, p99, "qos=0")
            if config == "tcp" and index == 0:
                fixture.messages(path, label, {0: [(2, 3), (5, 6), (14, 15)]})
    for run, p99 in enumerate([(41, 81), (40, 82)], start=1):
        fixture.hol(
            "02n_holpayload_g1", "holpayload", "tcp", 1, run, p99, payload="256"
        )
    for run, p99 in enumerate([(100, 100), (110, 110)], start=1):
        fixture.hol("02l_holrto_g1", "holrto", "tcp", 1, run, p99, "rto=default")
    fixture.record(
        "02j_holref_g1",
        PARAM_HEADER,
        [
            "holref_router_quic-ppub_qos0_loss1pct_run1",
            "holref",
            "router",
            "quic-ppub",
            1,
            1,
            "hol",
            0,
            "",
            "qos=0",
        ],
    )
    for config, loss, delivered in (
        ("tls", 1, 8000),
        ("tls", 10, 2000),
        ("quic-main", 1, 16000),
        ("quic-main", 10, 8000),
    ):
        path, label = fixture.throughput(
            "03k_tput_g1", "tput", config, loss, 1, delivered, 4000
        )
        if config == "tls" and loss == 1:
            with open(path / f"{label}_sub_resources.csv", "w") as handle:
                handle.write("timestamp,cpu_idle,cpu_busy\n" + "1,1.0,99.0\n" * 20)
    fixture.throughput(
        "03m_tputwindow_g1", "tputwindow", "tls", 1, 1, 8000, 4000, "qos=0;inflight=64"
    )
    fixture.throughput(
        "03m_tputwindow_g1", "tputwindow", "tls", 1, 1, 4000, 4000, "qos=1;inflight=256"
    )
    fixture.throughput("03i_qos1_g1", "qos1", "tls", 1, 1, 16000, 4000, old=True)
    fixture.connection("01b_connlat_g1", "conn-tcp", 1, 50_000, 52_000)
    fixture.connection("01b_connlat_g1", "conn-tcp", 2, 54_000, 56_000)
    fixture.finish()
    return root, rerun_numbers.collect(root)


def cell(numbers, phase, cell_id):
    return numbers["phases"][phase]["cells"][cell_id]


def test_tail_metric_is_the_mean_per_topic_p99_per_run(synthetic):
    _, numbers = synthetic
    tcp = cell(numbers, "holref", "holref_router_tcp_qos0_loss1pct")
    assert [run["p99_ms"] for run in tcp["runs"]] == [60.0, 61.0, 62.0]
    assert tcp["n"] == 3 and tcp["n_by_group"] == {"g1": 2, "g2": 1}
    summary = tcp["summary"]["p99_ms"]
    assert summary["median"] == 61.0 and summary["mean"] == 61.0
    assert summary["min"] == 60.0 and summary["max"] == 62.0
    assert summary["p90"] == pytest.approx(61.8)
    assert tcp["summary"]["p99_ms_group_median"] == {"g1": 60.5, "g2": 62.0}
    assert tcp["runs"][0]["delivered"] == 0.75


def test_median_latency_and_delivered_byte_rate_per_run(synthetic):
    _, numbers = synthetic
    tcp = cell(numbers, "holref", "holref_router_tcp_qos0_loss1pct")
    assert [run["median_ms"] for run in tcp["runs"]] == [30.0, 30.5, 31.0]
    assert tcp["summary"]["median_ms"]["median"] == 30.5
    rate = tcp["runs"][0]["measured_rate"]
    assert tcp["runs"][0]["delivered_kbytes_per_s"] == rate * 256 / 1000
    assert tcp["summary"]["delivered_kbytes_per_s"]["median"] == rate * 256 / 1000


def test_out_of_order_share_ignores_warmup_messages(synthetic):
    _, numbers = synthetic
    tcp = cell(numbers, "holref", "holref_router_tcp_qos0_loss1pct")
    traced = tcp["runs"][0]
    assert traced["ooo"] == pytest.approx(1 / 20)
    assert traced["emulation_applied"] is True
    assert traced["R"] == 0.0 and traced["R0"] == 0.0 and traced["E"] == 0.0
    assert tcp["runs"][1]["ooo"] is None
    assert tcp["summary"]["E"] == {"n": 1, "mean": 0.0, "half": None}


def test_pairwise_mann_whitney_between_arms(synthetic):
    _, numbers = synthetic
    rows = numbers["phases"]["holref"]["pairwise"]
    assert len(rows) == 1
    row = rows[0]
    assert (row["a"], row["b"]) == ("quic-ctl", "tcp")
    assert (row["n_a"], row["n_b"]) == (3, 3)
    assert (row["median_a"], row["median_b"]) == (12.0, 61.0)
    assert row["u"] == 0.0 and row["p"] == pytest.approx(0.1)
    assert row["context"]["loss"] == 1 and row["context"]["params"] == {"qos": "0"}


def test_missing_run_is_reported_and_does_not_fail(synthetic):
    _, numbers = synthetic
    broken = cell(numbers, "holref", "holref_router_quic-ppub_qos0_loss1pct")
    assert broken["n"] == 0 and broken["summary"] == {}
    assert broken["errors"][0]["label"] == "holref_router_quic-ppub_qos0_loss1pct_run1"
    assert "FileNotFoundError" in broken["errors"][0]["error"]
    assert "could not be read" in rerun_numbers.markdown(numbers)


def test_unique_throughput_ratio_and_degradation(synthetic):
    _, numbers = synthetic
    tls = cell(numbers, "tput", "tput_router_tls_loss1pct")
    run = tls["runs"][0]
    assert run["unique"] == 1000.0 and run["offered"] == 4000
    assert run["delivered_fraction"] == 0.25 and run["publish_rate"] == 4000
    assert run["sub_busy_p95"] == 99.0 and run["sub_saturated"] is True
    assert tls["summary"]["sub_saturated"] == ["tput_router_tls_loss1pct_run1"]
    assert tls["summary"]["unique"]["mean"] == 1000.0
    assert tls["summary"]["unique_unsaturated"]["n"] == 0
    quic = cell(numbers, "tput", "tput_router_quic-main_loss1pct")
    assert quic["runs"][0]["sub_saturated"] is False
    derived = numbers["phases"]["tput"]["derived"]
    ratios = {
        (row["numerator"], row["denominator"], row["loss"]): row
        for row in derived["same_loss_ratio"]
    }
    assert ratios[("quic-main", "tls", 1)]["ratio"] == 2.0
    assert ratios[("quic-main", "tls", 10)]["ratio"] == 4.0
    assert ratios[("quic-main", "tls", 1)]["low"] == 2.0
    degradation = {row["arm"]: row["ratio"] for row in derived["degradation_1_to_10"]}
    assert degradation == {"quic-main": 2.0, "tls": 4.0}
    assert [(r["reference"], r["quic"], r["ratio"]) for r in derived["fold_ratio"]] == [
        ("tls", "quic-main", 2.0)
    ]
    window = numbers["phases"]["tputwindow"]["derived"]["qos1_over_qos0"]
    assert [(r["numerator"], r["denominator"], r["ratio"]) for r in window] == [
        ("tls qos=1 inflight=256", "tls qos=0 inflight=64", 0.5)
    ]
    saturated = "Runs the subscriber-saturation rule would exclude (1)"
    assert saturated in rerun_numbers.markdown(numbers)


def test_connection_latency_per_cell(synthetic):
    _, numbers = synthetic
    summary = cell(numbers, "connlat", "connlat_router_conn-tcp_delay25_loss0pct")[
        "summary"
    ]
    assert summary["p50_ms"]["mean"] == 52.0 and summary["p50_ms"]["n"] == 2
    assert summary["p50_ms"]["half"] == pytest.approx(12.706 * 2.0, rel=1e-3)
    assert summary["p95_ms"]["median"] == 54.0


def test_consistency_lines_on_known_differences(synthetic):
    _, numbers = synthetic
    lines = rerun_consistency.report(numbers)
    text = "\n".join(lines)
    payload = next(
        line for line in lines if "holpayload 256 B" in line and " tcp " in line
    )
    assert payload.startswith("PASS reference cell p99 tcp loss 1%")
    assert "holref QoS 0 n=3 median=61.0 ms" in payload
    assert "holpayload 256 B n=2 median=61.0 ms" in payload
    assert "difference +0.0%" in payload and "Mann-Whitney p=1" in payload
    floor = next(line for line in lines if "holrto default floor" in line)
    assert floor.startswith("DIFF") and "n=2 median=105.0 ms" in floor
    assert "difference +72.1%" in floor
    control = next(line for line in lines if "tputwindow QoS 0 control" in line)
    assert control.startswith("PASS QoS 0 unique throughput tls loss 1%")
    assert "tput n=1 mean=1000.0 msg/s" in control and "not computed (n < 2)" in control
    repeated = next(
        line for line in lines if "qos1 phase QoS 0" in line and "loss 1%" in line
    )
    assert repeated.startswith("DIFF") and "difference +100.0%" in repeated
    assert "MISSING reference cell p99 quic-ctl loss 1%" in text
    assert lines[-1].startswith("SUMMARY PASS=2 DIFF=2 MISSING=")


def test_kruskal_wallis_over_the_series_of_the_reference_cell(synthetic):
    _, numbers = synthetic
    series = [line for line in rerun_consistency.report(numbers) if "SERIES" in line]
    assert series == [
        "SERIES reference cell p99 tcp loss 1%:"
        " holref QoS 0 n=3 median=61.00 ms"
        " | holpayload 256 B n=2 median=61.00 ms"
        " | holrto default floor n=2 median=105.00 ms"
        " | largest difference 44.00 ms | Kruskal-Wallis p=0.1328"
    ]


def test_kruskal_wallis_adds_the_series_without_publish_jitter(tmp_path):
    fixture = Fixture(tmp_path)
    for run, p99 in enumerate([(40, 80), (41, 81), (42, 82)], start=1):
        fixture.hol("02j_holref_g1", "holref", "tcp", 1, run, p99, "qos=0")
    for run, p99 in enumerate([(43, 83), (44, 84)], start=1):
        fixture.hol("02r_holjitter_g1", "holjitter", "tcp", 1, run, p99, "jitter=0")
    fixture.hol("02r_holjitter_g1", "holjitter", "tcp", 1, 1, (90, 90), "jitter=250")
    fixture.finish()
    lines = rerun_consistency.series_lines(rerun_numbers.collect(tmp_path))
    assert lines == [
        "SERIES reference cell p99 tcp loss 1% with holjitter jitter 0:"
        " holref QoS 0 n=3 median=61.00 ms"
        " | holjitter jitter 0 n=2 median=63.50 ms"
        " | largest difference 2.50 ms | Kruskal-Wallis p=0.08326"
    ]


def test_all_run_means_keep_the_runs_left_out_for_pacing(tmp_path):
    fixture = Fixture(tmp_path)
    for run, (delivered, offered) in enumerate([(8000, 1000), (4000, 500)], start=1):
        fixture.throughput(
            "03n_cleanrate_g1",
            "cleanrate",
            "quic-main",
            0,
            run,
            delivered,
            offered,
            rate=1000,
        )
    fixture.finish()
    numbers = rerun_numbers.collect(tmp_path)
    summary = next(iter(numbers["phases"]["cleanrate"]["cells"].values()))["summary"]
    assert summary["unique"]["n"] == 1 and summary["unique"]["mean"] == 1000.0
    assert summary["unique_all_runs"]["n"] == 2
    assert summary["unique_all_runs"]["mean"] == 750.0
    assert len(summary["pacing_excluded"]) == 1
    text = rerun_numbers.markdown(numbers)
    assert "**All runs, including those left out for pacing**" in text
    assert "| router quic-main rate=1000 | 0 | 2 | 750 ±3177 | - |" in text


def test_all_run_table_is_absent_when_no_run_is_left_out(synthetic):
    _, numbers = synthetic
    assert "All runs, including" not in rerun_numbers.markdown(numbers)


def run_script(name, *args):
    return subprocess.run(
        [sys.executable, str(ANALYSIS / name), *map(str, args)],
        capture_output=True,
        text=True,
        timeout=600,
        check=False,
    )


def test_command_line_writes_both_files(synthetic, tmp_path):
    root, numbers = synthetic
    result = run_script(
        "rerun_numbers.py", "--results", root, "--out", tmp_path, "--jobs", 2
    )
    assert result.returncode == 0, result.stderr
    written = json.loads((tmp_path / "numbers.json").read_text())
    assert written["phases"].keys() == numbers["phases"].keys()
    assert written["phases"]["tput"] == numbers["phases"]["tput"]
    text = (tmp_path / "numbers.md").read_text()
    for title, _ in rerun_numbers.SECTIONS:
        assert f"## {title}" in text
    assert "## Experiment 4: single-connection limits\n\nNo data yet." in text
    assert (
        "| router tcp qos=0 | 1 | 3 | g1:2 g2:1 | 61.0 | 61.0 | 60.0 | 62.0 | 61.8 |"
        in text
    )
    checked = run_script("rerun_consistency.py", "--numbers", tmp_path / "numbers.json")
    assert checked.returncode == 0, checked.stderr
    assert checked.stdout.splitlines() == rerun_consistency.report(numbers)


@pytest.mark.skipif(not SMOKE.exists(), reason="smoke data is not in this checkout")
def test_smoke_data_covers_every_cell_type(tmp_path):
    result = run_script("rerun_numbers.py", "--results", SMOKE, "--out", tmp_path)
    assert result.returncode == 0, result.stderr
    numbers = json.loads((tmp_path / "numbers.json").read_text())
    manifests = {
        row["label"]
        for directory in SMOKE.iterdir()
        if (directory / "manifest.csv").exists()
        for row in csv.DictReader(open(directory / "manifest.csv", newline=""))
    }
    runs = [
        run
        for data in numbers["phases"].values()
        for entry in data["cells"].values()
        for run in entry["runs"]
    ]
    assert {run["label"] for run in runs} == manifests
    assert not [run for run in runs if "error" in run]
    assert set(numbers["phases"]) == {
        "connlat",
        "holref",
        "holsweep",
        "holrto",
        "holemqx",
        "holpayload",
        "tput",
        "tputmethod",
        "tputwindow",
        "capped",
        "paced",
        "limits",
    }
    for phase in ("holref", "holsweep", "holrto", "holemqx", "holpayload"):
        for entry in numbers["phases"][phase]["cells"].values():
            run = entry["runs"][0]
            assert run["p99_ms"] > 25 and 0 < run["delivered"] <= 1.01
            assert run["ooo"] is not None and run["emulation_applied"] is True
            assert -1 <= run["E"] <= 1 and 0 <= run["R0"] <= 1
            assert run["C"] <= 1 and (run["C"] >= run["E"] or run["E"] < 0)
    quic = [r for r in runs if r["label"].startswith("holref_router_quic")]
    assert quic and all(
        r["quic"]["sent_packets"] > r["quic"]["lost_packets"] > 0 for r in quic
    )
    floors = numbers["phases"]["holrto"]["cells"]
    sampled = {
        entry["key"]["params"]["rto"]: entry["runs"][0]["tcp_info"]
        for entry in floors.values()
    }
    assert sampled["default"]["rto_ms_median"] > sampled["50"]["rto_ms_median"] > 50
    assert all(info["host_timeouts"] >= 0 for info in sampled.values())
    for entry in numbers["phases"]["holemqx"]["cells"].values():
        assert entry["summary"]["layout"] == {
            "expected": rerun_numbers.EMQX_LAYOUT[entry["key"]["config"]],
            "ok": 1,
            "checked": 1,
        }
    for phase in ("tput", "tputmethod", "tputwindow", "capped", "paced"):
        for entry in numbers["phases"][phase]["cells"].values():
            run = entry["runs"][0]
            assert run["unique"] > 0 and run["offered"] > 0
            assert run["broker_cpu"] > 0 and run["sub_busy_p95"] is not None
            assert run["pacing_problem"] is None
    limits = numbers["phases"]["limits"]["cells"].values()
    modelled = [entry for entry in limits if entry["summary"].get("model")]
    assert len(modelled) == 20
    for entry in modelled:
        model = entry["summary"]["model"]
        assert model["predicted"] == min(
            model["stream_bound"], model["connection_bound"]
        )
        assert model["binding"] in rerun_numbers.limits_model.BINDING_LIMITS
        assert 0.7 < model["measured_over_predicted"] < 1.1
    latency = numbers["phases"]["connlat"]["cells"].values()
    assert all(
        entry["summary"]["p95_ms"]["mean"] >= entry["summary"]["p50_ms"]["mean"]
        for entry in latency
    )
    text = (tmp_path / "numbers.md").read_text()
    assert text.count("\n### ") == 12
    checked = run_script("rerun_consistency.py", "--numbers", tmp_path / "numbers.json")
    assert checked.returncode == 0, checked.stderr
    assert checked.stdout.splitlines()[-1].startswith("SUMMARY PASS=")
    assert "NOTE tputmethod has no router mode" in checked.stdout


def hol_cell(config, values, params=None, phase="holsweep", field="K"):
    key = {
        "phase": phase,
        "mode": "router",
        "config": config,
        "loss": 1,
        "workload": "hol",
        "payload": None,
        "rate": None,
        "params": params or {},
    }
    name = f"{config} {json.dumps(key['params'], sort_keys=True)}"
    return name, {"id": name, "key": key, "runs": [{field: v} for v in values]}


def write_trace(path, rows):
    with open(path, "w", newline="") as handle:
        writer = csv.writer(handle, lineterminator="\n")
        writer.writerow(["topic_idx", "seq", "publish_ns", "stream_id"])
        writer.writerows(rows)


def test_burst_spread_is_the_gap_between_first_and_last_send_of_a_burst(tmp_path):
    trace = tmp_path / "run_messages.csv"
    write_trace(
        trace,
        [
            [0, 0, T0, 0],
            [1, 0, T0 + 30_000, 0],
            [0, 1, T0 + 1_000_000, 0],
            [1, 1, T0 + 1_010_000, 0],
            [0, 2, T0 + 2_000_000, 0],
            [0, 0, T0 + 5_000_000_000, 0],
            [1, 0, T0 + 5_000_020_000, 0],
        ],
    )
    spread = rerun_numbers.burst_spread(trace)
    assert spread["bursts"] == 4
    assert spread["median_ms"] == pytest.approx(0.015)
    assert spread["max_ms"] == pytest.approx(0.03)


def test_burst_spread_of_a_case_is_summarised_and_printed(synthetic):
    _, numbers = synthetic
    traced = cell(numbers, "holref", "holref_router_tcp_qos0_loss1pct")
    assert traced["runs"][0]["burst_spread"] == {
        "bursts": 20,
        "median_ms": 0.0,
        "max_ms": 0.0,
    }
    assert traced["summary"]["burst_spread_ms"] == {
        "runs": 1,
        "median_of_run_medians": 0.0,
        "max": 0.0,
    }
    text = rerun_numbers.markdown(numbers)
    assert "**Spread of the scheduled send times within a burst**" in text
    assert "| router tcp qos=0 | 1 | 1 | 0.000 | 0.000 |" in text


def test_pairwise_test_on_co_delayed_topics():
    cells = dict(
        [
            hol_cell("quic-ctl", [5.0, 5.2, 5.4, 5.6]),
            hol_cell("quic-ptopic", [2.0, 2.2, 2.4, 2.6]),
        ]
    )
    rows = rerun_numbers.pairwise(cells, "K")
    assert len(rows) == 1
    row = rows[0]
    assert (row["a"], row["b"]) == ("quic-ctl", "quic-ptopic")
    assert (row["median_a"], row["median_b"]) == pytest.approx((5.3, 2.3))
    assert row["u"] == 16.0 and row["p"] == pytest.approx(2 / 70)
    assert rerun_numbers.pairwise(cells) == []


def test_adjacent_steps_compare_neighbouring_values_of_one_parameter():
    cells = dict(
        [
            hol_cell("quic-ppub", [0.2, 0.3, 0.4], {"topics": "2", "holrate": "500"}),
            hol_cell("quic-ppub", [5.0, 5.1, 5.2], {"topics": "16", "holrate": "500"}),
            hol_cell("quic-ppub", [1.7, 4.0, 7.0], {"topics": "32", "holrate": "500"}),
            hol_cell("quic-ppub", [0.1, 0.2, 0.3], {"topics": "8", "holrate": "125"}),
            hol_cell("tcp", [6.0, 6.1, 6.2], {"topics": "32", "holrate": "500"}),
        ]
    )
    rows = rerun_numbers.adjacent_steps(cells)
    steps = [(r["arm"], r["varied"], r["low"], r["high"]) for r in rows]
    assert steps == [("quic-ppub", "topics", 2, 16), ("quic-ppub", "topics", 16, 32)]
    last = rows[1]
    assert last["fixed"] == {"holrate": "500"}
    assert (last["min_high"], last["max_high"]) == (1.7, 7.0)
    assert last["mean_low"] == pytest.approx(5.1)
    assert last["u"] == 6.0 and last["p"] == pytest.approx(0.7)


def test_tests_on_co_delayed_topics_are_printed():
    cells = dict(
        [
            hol_cell("quic-ppub", [5.0, 5.1, 5.2], {"topics": "16"}),
            hol_cell("quic-ppub", [1.7, 4.0, 7.0], {"topics": "32"}),
            hol_cell("tcp", [6.0, 6.1, 6.2], {"topics": "32"}),
        ]
    )
    pairs = rerun_numbers.pairwise_table(rerun_numbers.pairwise(cells, "K"), 2)
    assert "| router loss=1 topics=32 | quic-ppub | tcp | 3 | 3 | 4.00 | 6.10 |" in (
        "\n".join(pairs)
    )
    steps = rerun_numbers.adjacent_table(rerun_numbers.adjacent_steps(cells))
    assert (
        "| router quic-ppub | 1 | - | topics | 16 | 32 | 3 | 3 | 5.10 | 4.23 "
        "| 1.70 | 7.00 | 6.0 | 0.7 |" in steps
    )


def test_wildcard_subscriber_of_per_topic_delivery_has_a_stream_per_topic(tmp_path):
    trace = tmp_path / "run_messages.csv"
    write_trace(trace, [[t, s, T0, 3 + 2 * t] for t in range(8) for s in range(3)])
    layout = rerun_numbers.stream_layout(trace, "mqtt5-pertopic-wildcard", 8)
    assert layout == {
        "expected": "per-topic",
        "data_streams": 8,
        "topic_stream_pairs": 8,
        "ok": True,
    }
    write_trace(trace, [[t, s, T0, 4] for t in range(8) for s in range(3)])
    assert not rerun_numbers.stream_layout(trace, "mqtt5-pertopic-wildcard", 8)["ok"]
    assert "emqxpackets" in rerun_numbers.LAYOUT_PHASES
