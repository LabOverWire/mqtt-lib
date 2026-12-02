import importlib
import subprocess
import sys
from pathlib import Path

import pytest

EXPERIMENTS = Path(__file__).resolve().parent.parent
ANALYSIS = EXPERIMENTS / "analysis"
FIGURES = ANALYSIS / "figures"
SMOKE = EXPERIMENTS / "results-revision" / "smoke-rerun"
sys.path.insert(0, str(ANALYSIS))

limits_model = importlib.import_module("limits_model")
rerun_numbers = importlib.import_module("rerun_numbers")

SCRIPTS = [
    "fig08_connection_latency.py",
    "fig09_throughput_vs_loss.py",
    "fig_emqx_mapping.py",
    "fig_hol_excess.py",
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


def test_ceiling_is_the_median_rate_of_cells_no_transport_limit_binds():
    cells = [
        (33_000.0, 34_700.0),
        (3_900.0, 3_700.0),
        (265_000.0, 130_000.0),
        (132_000.0, 126_000.0),
        (1_059_000.0, 129_700.0),
    ]
    ceiling = limits_model.rate_ceiling(cells)
    assert ceiling == 129_700.0
    assert limits_model.predicted_rate(265_000.0, ceiling) == 129_700.0
    assert limits_model.predicted_rate(3_900.0, ceiling) == 3_900.0


def test_ceiling_is_absent_when_a_transport_limit_binds_every_cell():
    assert limits_model.rate_ceiling([(33_000.0, 34_700.0)]) is None
    assert limits_model.rate_ceiling([]) is None
    assert limits_model.predicted_rate(33_000.0, None) == 33_000.0


def test_limits_cells_share_one_ceiling():
    numbers = rerun_numbers.collect(SMOKE, phases=("limits",))
    assert set(numbers["phases"]) == {"limits"}
    models = [
        entry["summary"]["model"]
        for entry in numbers["phases"]["limits"]["cells"].values()
        if entry["summary"].get("model")
    ]
    assert len({model["ceiling"] for model in models}) == 1
    ceiling = models[0]["ceiling"]
    unbound = [model["measured"] for model in models if model["bound"] >= ceiling]
    assert unbound and min(unbound) <= ceiling <= max(unbound)
    for model in models:
        assert model["predicted"] == min(model["bound"], ceiling)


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
        f"Figure_{number}" for number in range(3, 12)
    )
    assert not list((tmp_path / "out").glob("*.pdf"))
