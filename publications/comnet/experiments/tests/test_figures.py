import importlib
import subprocess
import sys
from pathlib import Path

import pytest

EXPERIMENTS = Path(__file__).resolve().parent.parent
ANALYSIS = EXPERIMENTS / "analysis"
FIGURES = ANALYSIS / "figures"
SMOKE = EXPERIMENTS / "results" / "smoke-rerun"
sys.path.insert(0, str(ANALYSIS))

limits_model = importlib.import_module("limits_model")
paper_numbers = importlib.import_module("paper_numbers")

SCRIPTS = [
    "fig08_connection_latency.py",
    "fig09_throughput_vs_loss.py",
    "fig_emqx_mapping.py",
    "fig_hol_excess.py",
    "fig_hol_jitter.py",
    "fig_hol_qos1.py",
    "fig_payload_sweep.py",
    "fig_tcp_rto.py",
    "fig_transport_limits.py",
]


def run_figure(name, results, out):
    return subprocess.run(
        [sys.executable, str(FIGURES / name), "--results", results, "--out", out],
        capture_output=True,
        text=True,
        env={"MPLBACKEND": "Agg", "PATH": ""},
    )


RTT = 0.0253
MODEL_FIELDS = {
    "strategy",
    "rtt_ms",
    "stream_limit",
    "stream_window",
    "credit_over_rtt",
    "window_over_rtt",
    "stream_bound",
    "connection_bound",
    "predicted",
    "binding",
    "measured",
    "measured_over_predicted",
    "in_flight",
    "stream_data_blocked",
    "data_blocked",
    "streams_blocked_uni",
}


def model_cell(numbers, label):
    return numbers["phases"]["limits"]["cells"][label]["summary"]["model"]


def test_per_publish_is_bound_by_stream_credit():
    stream = limits_model.stream_bound("per-publish", 8, 100, 262_144, RTT)
    connection = limits_model.connection_bound(RTT)
    assert stream == pytest.approx(100 / RTT)
    assert connection == pytest.approx(1_048_576 / RTT / 274)
    assert limits_model.predicted_rate(stream, connection) == stream
    assert limits_model.binding_limit("per-publish", stream, connection) == (
        "stream credit"
    )


def test_stream_window_binds_until_it_reaches_the_connection_window():
    connection = limits_model.connection_bound(RTT)
    narrow = limits_model.stream_bound("control-only", 8, 100, 262_144, RTT)
    assert narrow == pytest.approx(connection / 4)
    assert limits_model.predicted_rate(narrow, connection) == narrow
    assert limits_model.binding_limit("control-only", narrow, connection) == (
        "stream window"
    )
    wide = limits_model.stream_bound("per-topic", 8, 100, 262_144, RTT)
    assert wide == pytest.approx(2 * connection)
    assert limits_model.predicted_rate(wide, connection) == connection
    assert limits_model.binding_limit("per-topic", wide, connection) == (
        "connection window"
    )


@pytest.mark.parametrize(
    "strategy,topics,window",
    [
        ("per-topic", 4, 262_144),
        ("per-topic", 8, 131_072),
        ("control-only", 8, 1_048_576),
    ],
)
def test_equal_stream_and_connection_bounds_are_reported_together(
    strategy, topics, window
):
    connection = limits_model.connection_bound(RTT)
    stream = limits_model.stream_bound(strategy, topics, 100, window, RTT)
    assert stream == pytest.approx(connection)
    assert limits_model.predicted_rate(stream, connection) == pytest.approx(connection)
    assert limits_model.binding_limit(strategy, stream, connection) == (
        "stream and connection window"
    )


def test_bounds_within_one_percent_coincide():
    assert limits_model.binding_limit("per-topic", 99_500.0, 100_000.0) == (
        "stream and connection window"
    )
    assert limits_model.binding_limit("per-topic", 100_500.0, 100_000.0) == (
        "stream and connection window"
    )
    assert limits_model.binding_limit("per-topic", 98_000.0, 100_000.0) == (
        "stream window"
    )
    assert limits_model.binding_limit("per-topic", 102_000.0, 100_000.0) == (
        "connection window"
    )
    assert limits_model.binding_limit("per-publish", 99_500.0, 100_000.0) == (
        "stream credit"
    )


@pytest.mark.skipif(not SMOKE.exists(), reason="smoke data is not in this checkout")
def test_limits_cells_carry_both_bounds_and_the_binding_limit():
    numbers = paper_numbers.collect(SMOKE, phases=("limits",))
    assert set(numbers["phases"]) == {"limits"}
    models = [
        entry["summary"]["model"]
        for entry in numbers["phases"]["limits"]["cells"].values()
        if entry["summary"].get("model")
    ]
    assert len(models) == 20
    for model in models:
        assert set(model) == MODEL_FIELDS
        rtt = model["rtt_ms"] / 1000.0
        assert model["connection_bound"] == pytest.approx(1_048_576 / rtt / 274)
        assert model["predicted"] == min(
            model["stream_bound"], model["connection_bound"]
        )
        assert model["measured_over_predicted"] == pytest.approx(
            model["measured"] / model["predicted"]
        )
        assert 0.7 < model["measured_over_predicted"] < 1.1
    assert {model["binding"] for model in models} == set(limits_model.BINDING_LIMITS)


@pytest.mark.skipif(not SMOKE.exists(), reason="smoke data is not in this checkout")
def test_limits_cells_name_the_limit_the_blocked_counters_show():
    numbers = paper_numbers.collect(SMOKE, phases=("limits",))
    credit = model_cell(
        numbers, "limits_router_quic-ppub_topics8_streams100_delay10_loss2pct"
    )
    assert credit["binding"] == "stream credit"
    assert credit["predicted"] == credit["stream_bound"] == credit["credit_over_rtt"]
    assert credit["connection_bound"] > 30 * credit["stream_bound"]
    window = model_cell(
        numbers, "limits_router_quic-ctl_topics8_window262144_delay25_loss2pct"
    )
    assert window["binding"] == "stream window"
    assert window["predicted"] == window["stream_bound"] == window["window_over_rtt"]
    assert window["stream_data_blocked"] > 0 and window["data_blocked"] == 0
    connection = model_cell(
        numbers, "limits_router_quic-ptopic_topics8_window262144_delay25_loss2pct"
    )
    assert connection["binding"] == "connection window"
    assert connection["predicted"] == connection["connection_bound"]
    assert connection["stream_bound"] == pytest.approx(2 * connection["predicted"])
    assert connection["data_blocked"] > 0 and connection["stream_data_blocked"] == 0
    both = model_cell(
        numbers, "limits_router_quic-ptopic_topics8_window131072_delay25_loss2pct"
    )
    assert both["binding"] == "stream and connection window"
    assert both["stream_bound"] == pytest.approx(both["connection_bound"])
    assert both["data_blocked"] > 0 and both["stream_data_blocked"] > 0
    assert both["measured_over_predicted"] < connection["measured_over_predicted"]


@pytest.mark.parametrize("script", SCRIPTS)
def test_figure_script_reports_a_phase_without_data(script, tmp_path):
    done = run_figure(script, tmp_path, tmp_path / "out")
    assert done.returncode == 1
    assert "Traceback" not in done.stderr
    assert done.stderr.startswith(f"{script}: phase ")
    assert not list((tmp_path / "out").glob("*.pdf"))


def test_generate_all_names_the_figures_waiting_on_data(tmp_path):
    done = run_figure("generate_all.py", tmp_path, tmp_path / "out")
    assert done.returncode == 0, done.stderr
    assert done.stdout.splitlines()[-1] == "Waiting on data: " + ", ".join(
        f"Figure_{number}" for number in range(3, 13)
    )
    assert not list((tmp_path / "out").glob("*.pdf"))
