import csv
import importlib
import subprocess
import sys
from pathlib import Path

EXPERIMENTS = Path(__file__).resolve().parent.parent
ANALYSIS = EXPERIMENTS / "analysis"
SCRIPT = ANALYSIS / "loss_emulation_check.py"
sys.path.insert(0, str(ANALYSIS))

loss_emulation_check = importlib.import_module("loss_emulation_check")

HEADER = ["label", "phase", "mode", "config", "loss", "run"]
BASE_SENT = 5_000_000
BASE_DROPPED = 40_000


def snapshot(sent, dropped):
    return (
        "=== tc ===\n"
        "qdisc prio 1: root refcnt 5 bands 3 priomap 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2\n"
        f" Sent 999 bytes {sent + 7} pkt (dropped {dropped}, overlimits 0 requeues 3) \n"
        " backlog 0b 0p requeues 3\n"
        "qdisc netem 10: parent 1:1 limit 100000 delay 9.93ms loss 1%\n"
        f" Sent {sent * 1200} bytes {sent} pkt (dropped {dropped}, overlimits 0 requeues 0) \n"
        " backlog 0b 0p requeues 0\n"
        "qdisc clsact ffff: parent ffff:fff1 \n"
        " Sent 123 bytes 456 pkt (dropped 0, overlimits 0 requeues 0) \n"
        " backlog 0b 0p requeues 0\n"
        "=== ingress ===\n"
        "1\n"
    )


def write_run(directory, label, side, sent, dropped):
    (directory / f"{label}_{side}_before.txt").write_text(
        snapshot(BASE_SENT, BASE_DROPPED)
    )
    (directory / f"{label}_{side}_after.txt").write_text(
        snapshot(BASE_SENT + sent, BASE_DROPPED + dropped)
    )


def write_manifest(directory, rows):
    with open(directory / "manifest.csv", "w", newline="") as handle:
        writer = csv.writer(handle, lineterminator="\n")
        writer.writerow(HEADER)
        writer.writerows(rows)


def build_results(tmp_path):
    results = tmp_path / "results"
    tput = results / "03k_tput_g1"
    method = results / "03l_tputmethod_g1"
    stray = results / "campaign-logs"
    for directory in (tput, method, stray):
        directory.mkdir(parents=True)
    (stray / "notes.txt").write_text("no manifest here\n")

    write_manifest(
        tput,
        [
            ["inside", "tput", "router", "tcp", "1", "1"],
            ["outside", "tput", "router", "tcp", "1", "2"],
            ["clean", "tput", "router", "tcp", "0", "1"],
            ["nocounters", "tput", "router", "tcp", "2", "1"],
        ],
    )
    write_run(tput, "inside", "router", 990_000, 10_000)
    write_run(tput, "outside", "router", 985_000, 15_000)
    write_run(tput, "clean", "router", 1_000_000, 0)

    write_manifest(
        method,
        [
            ["single_ok", "tputmethod", "single", "tls", "0.5", "1"],
            ["legacy_bad", "tputmethod", "legacy", "tls", "1", "1"],
            ["tbf_bad", "tputmethod", "tbf", "tls", "1", "1"],
        ],
    )
    write_run(method, "single_ok", "router", 995_000, 5_000)
    for label in ("legacy_bad", "tbf_bad"):
        write_run(method, label, "router", 1_000_000, 0)
        write_run(method, label, "broker", 500_000, 500_000)
    return results


def test_run_inside_interval_is_checked_and_not_flagged(tmp_path):
    report = loss_emulation_check.check_results(build_results(tmp_path))
    inside = next(check for check in report.checks if check.label == "inside")
    assert inside.packets == 1_000_000
    assert inside.dropped == 10_000
    assert inside.fraction == 0.01
    assert inside.loss == 0.01
    assert 0 < inside.bound < 0.001
    assert not inside.outside


def test_run_outside_interval_is_flagged(tmp_path):
    report = loss_emulation_check.check_results(build_results(tmp_path))
    assert [check.label for check in report.outliers] == ["outside"]
    outlier = report.outliers[0]
    assert outlier.fraction == 0.015
    assert abs(outlier.fraction - outlier.loss) > outlier.bound


def test_zero_loss_run_is_skipped(tmp_path):
    report = loss_emulation_check.check_results(build_results(tmp_path))
    labels = {check.label for check in report.checks}
    assert "clean" not in labels
    assert "clean" not in {item.label for item in report.unusable}


def test_broker_side_modes_are_skipped(tmp_path):
    report = loss_emulation_check.check_results(build_results(tmp_path))
    labels = {check.label for check in report.checks}
    assert labels == {"inside", "outside", "single_ok"}
    assert {check.mode for check in report.checks} == {"router", "single"}


def test_missing_counters_are_reported_not_counted(tmp_path):
    report = loss_emulation_check.check_results(build_results(tmp_path))
    assert [(item.label, item.reason) for item in report.unusable] == [
        ("nocounters", "router netem counters missing")
    ]
    assert len(report.checks) == 3
    assert report.expected_by_chance == 0.003


def test_cli_report(tmp_path):
    results = build_results(tmp_path)
    completed = subprocess.run(
        [sys.executable, str(SCRIPT), "--results", str(results)],
        capture_output=True,
        text=True,
        check=True,
    )
    out = completed.stdout
    assert "runs checked: 3" in out
    assert "outside 99.9% binomial interval: 1" in out
    assert "expected by chance (0.001 x runs): 0.00" in out
    assert "03k_tput_g1/outside: 0.0100 / 0.015000 / " in out
    assert "/ 1000000" in out
    assert "03l_tputmethod_g1" in out
    assert "campaign-logs" not in out
    assert "03k_tput_g1/nocounters: router netem counters missing" in out
