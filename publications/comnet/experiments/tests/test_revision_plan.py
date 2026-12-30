import csv
import hashlib
import importlib.util
import json
import os
import re
import subprocess
from collections import Counter
from pathlib import Path

import pytest
import test_harness_ordering as harness

EXPERIMENTS = Path(__file__).resolve().parent.parent
PARALLEL = EXPERIMENTS / "parallel"
RUNNER = PARALLEL / "03e_single_segment.sh"
SHA = harness.SHA
mock = harness.mock

ROWS_PER_GROUP = {
    "holref": 160,
    "holsweep": 256,
    "holrto": 20,
    "holemqx": 100,
    "holpayload": 240,
    "holpackets": 27,
    "payloadpackets": 21,
    "sweeppackets": 24,
    "holjitter": 80,
    "emqxpackets": 72,
    "holgrid": 180,
    "tput": 175,
    "tputmethod": 150,
    "tputwindow": 180,
    "limits": 208,
    "connlat": 75,
}
DEFAULT_RUNS = {phase: 5 for phase in ROWS_PER_GROUP} | {
    "holsweep": 4,
    "limits": 4,
    "holpackets": 3,
    "payloadpackets": 3,
    "sweeppackets": 3,
    "holjitter": 4,
    "emqxpackets": 4,
    "holgrid": 2,
}
EXPERIMENT_DIRS = {
    "holref": "02j_holref_g1",
    "holsweep": "02k_holsweep_g1",
    "holrto": "02l_holrto_g1",
    "holemqx": "02m_holemqx_g1",
    "holpayload": "02n_holpayload_g1",
    "holpackets": "02o_holpackets_g1",
    "payloadpackets": "02p_payloadpackets_g1",
    "sweeppackets": "02q_sweeppackets_g1",
    "holjitter": "02r_holjitter_g1",
    "emqxpackets": "02s_emqxpackets_g1",
    "holgrid": "02t_holgrid_g1",
    "tput": "03k_tput_g1",
    "tputmethod": "03l_tputmethod_g1",
    "tputwindow": "03m_tputwindow_g1",
    "limits": "04c_limits_g1",
    "connlat": "01b_connlat_g1",
}
CELL_KEYS = ("phase", "mode", "config", "loss", "workload", "payload", "params")
STRATEGY_CONFIGS = {
    "control-only": "quic-ctl",
    "per-topic": "quic-ptopic",
    "per-publish": "quic-ppub",
}
REMOTE_TRAP = """#!/usr/bin/env bash
printf '%s %s\\n' "$0" "$*" >> "$TRAP_LOG"
exit 97
"""
EMQX_CASES = """    *"bench --help"*) echo "--hol-subscription-streams" ;;
    *"emqx ctl status"*) echo "Node emqx@127.0.0.1 is started" ;;
    *"emqx ctl listeners"*) printf 'quic:default\\n  running         : true\\n' ;;
    *"pgrep -o -u emqx"*) echo 777 ;;
    *"rto_min.sh apply"*"""


def found(pattern, text, flags=0):
    match = re.search(pattern, text, flags)
    assert match is not None, pattern
    return match


def load_plan_module():
    spec = importlib.util.spec_from_file_location("plan03e", PARALLEL / "03e_plan.py")
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


PLAN = load_plan_module()
HOP_US = int(
    found(r'^ROUTER_HOP_US="(\d+)"$', (PARALLEL / "group1.env").read_text(), re.M)[1]
)


def delay_us(milliseconds):
    return str(max(milliseconds * 1000 - HOP_US, 0))


BROKER_IP = found(
    r'^BROKER_IP="([^"]+)"$', (PARALLEL / "group1.env").read_text(), re.M
)[1]


def cell_of(row):
    return tuple(str(row[key]) for key in CELL_KEYS)


def params_of(row):
    return dict(pair.split("=") for pair in row["params"].split(";") if pair)


def cells(phase):
    return {cell_of(row) for row in PLAN.build(phase, 1, 1)}


def script_array(name, variable):
    text = (PARALLEL / name).read_text()
    body = found(rf"{variable}=\(\n(.*?)\n\s*\)", text, re.S)[1]
    return [tuple(entry.split()) for entry in re.findall(r'"([^"]+)"', body)]


@pytest.mark.parametrize("phase", sorted(ROWS_PER_GROUP))
def test_default_plan_has_expected_rows_and_each_cell_once_per_run(phase):
    rows = PLAN.build(phase, 1, 1)
    runs = DEFAULT_RUNS[phase]
    assert PLAN.default_runs(phase) == runs
    assert len(rows) == ROWS_PER_GROUP[phase]
    assert [row["order"] for row in rows] == list(range(1, len(rows) + 1))
    per_cell = Counter(cell_of(row) for row in rows)
    repeats = {
        str(size): count for size, count in PLAN.PHASE_REPEATS.get(phase, {}).items()
    }
    assert all(
        count == runs * repeats.get(key[CELL_KEYS.index("payload")], 1)
        for key, count in per_cell.items()
    )
    per_run = Counter((cell_of(row), row["run"]) for row in rows)
    assert set(per_run.values()) == {1}
    most_runs = runs * max(repeats.values(), default=1)
    assert {row["run"] for row in rows} == set(range(1, most_runs + 1))


@pytest.mark.parametrize("phase", sorted(ROWS_PER_GROUP))
def test_groups_share_content_and_differ_in_order(phase):
    plans = [PLAN.build(phase, group, 1) for group in (1, 2, 3)]
    sequences = [[(cell_of(row), row["run"]) for row in plan] for plan in plans]
    assert sorted(sequences[0]) == sorted(sequences[1]) == sorted(sequences[2])
    assert sequences[0] != sequences[1]
    assert sequences[0] != sequences[2]
    assert sequences[1] != sequences[2]
    assert sequences[0] == [
        (cell_of(row), row["run"]) for row in PLAN.build(phase, 1, 1)
    ]


@pytest.mark.parametrize("phase", sorted(ROWS_PER_GROUP))
def test_runs_override_scales_every_cell(phase):
    rows = PLAN.build(phase, 2, 1, 2)
    assert len(rows) * DEFAULT_RUNS[phase] == ROWS_PER_GROUP[phase] * 2
    counts = set(Counter(cell_of(row) for row in rows).values())
    assert counts == ({2, 10} if phase == "payloadpackets" else {2})


def test_existing_fixed_run_plans_keep_their_size():
    assert len(PLAN.build("capped", 1, 1)) == 108
    assert len(PLAN.build("paced", 1, 1)) == 36
    assert len(PLAN.build("cleanrate", 1, 1)) == 63
    assert len(PLAN.build("qos1", 1, 1)) == 150
    assert len(PLAN.build("payload", 1, 1)) == 240
    assert all("params" not in row for row in PLAN.build("capped", 1, 1))


def test_holref_cells():
    expected = {
        ("holref", "router", config, str(loss), "hol", "", f"qos={qos}")
        for config in ("tcp", "quic-ctl", "quic-ptopic", "quic-ppub")
        for loss in (0, 1, 2, 5)
        for qos in (0, 1)
    }
    assert cells("holref") == expected


def test_holsweep_cells_match_the_old_sweep_script():
    old = script_array("02c_topic_rate_sweep_v5.sh", "CELLS")
    assert len(old) == 8
    expected = {
        (
            "holsweep",
            "router",
            config,
            str(loss),
            "hol",
            "",
            f"topics={topics};holrate={rate}",
        )
        for config in ("tcp", "quic-ctl", "quic-ptopic", "quic-ppub")
        for loss in (1, 5)
        for topics, rate in old
    }
    assert cells("holsweep") == expected


def test_holrto_and_holemqx_cells():
    assert cells("holrto") == {
        ("holrto", "router", "tcp", str(loss), "hol", "", f"rto={floor}")
        for loss in (1, 5)
        for floor in ("default", "50")
    }
    arms = found(
        r'ARMS:=([^}"]+)\}',
        (PARALLEL / "02i_emqx_stream_mapping_revision.sh").read_text(),
    )[1].split()
    assert len(arms) == 5
    assert cells("holemqx") == {
        ("holemqx", "router", arm, str(loss), "hol", "", "")
        for arm in arms
        for loss in (0, 1, 2, 5)
    }
    assert cells("emqxpackets") == {
        ("emqxpackets", "router", arm, str(loss), "hol", "", "")
        for arm in [*arms, "mqtt5-pertopic-wildcard"]
        for loss in (1, 2, 5)
    }


def test_throughput_cells():
    assert cells("tput") == {
        ("tput", "router", config, str(loss), "tput", "", "")
        for config in PLAN.SWEEP_CONFIGS
        for loss in (0, 1, 2, 5, 10)
    }
    assert len(PLAN.SWEEP_CONFIGS) == 7
    assert cells("tputmethod") == {
        ("tputmethod", mode, config, str(loss), "tput", "", "")
        for mode in ("legacy", "tbf", "single")
        for config in ("tls", "quic-main")
        for loss in (0, 1, 2, 5, 10)
    }
    qos1 = {
        (
            "tputwindow",
            "router",
            config,
            str(loss),
            "tput",
            "",
            f"qos=1;inflight={window}",
        )
        for config in ("tcp", "tls", "quic-main")
        for loss in (0, 1, 2)
        for window in (64, 256, 1024)
    }
    controls = {
        ("tputwindow", "router", config, str(loss), "tput", "", "qos=0;inflight=64")
        for config in ("tcp", "tls", "quic-main")
        for loss in (0, 1, 2)
    }
    assert cells("tputwindow") == qos1 | controls


def old_limit_cell(strategy, topics, streams, window, delay, loss, mode, rate):
    params = [f"topics={topics}"]
    if streams != "def":
        params.append(f"streams={streams}")
    if window != "def":
        params.append(f"window={window}")
    params.append(f"delay={delay}")
    if mode == "hol":
        params.append(f"holrate={rate}")
    return (
        "limits",
        "router",
        STRATEGY_CONFIGS[strategy],
        str(loss),
        "hol" if mode == "hol" else "tput1c",
        "",
        ";".join(params),
    )


def test_limits_cells_cover_both_old_scripts():
    expected = set()
    for strategy in STRATEGY_CONFIGS:
        for topics in (1, 2, 4, 8, 16):
            expected.add(
                old_limit_cell(strategy, topics, "def", "def", 25, 2, "tput", 0)
            )
    text = (PARALLEL / "04_transport_limits_v5.sh").read_text()
    part_b = found(r"    B\)\n        CELLS=\(\n(.*?)\n        \)", text, re.S)[1]
    part_b_cells = [entry.split() for entry in re.findall(r'"([^"]+)"', part_b)]
    assert len(part_b_cells) == 14
    for entry in part_b_cells:
        expected.add(old_limit_cell(*entry))
    for window in (131072, 262144, 1048576):
        expected.add(old_limit_cell("control-only", 8, "def", window, 25, 2, "tput", 0))
        expected.add(old_limit_cell("per-topic", 1, "def", window, 25, 2, "tput", 0))
        expected.add(old_limit_cell("per-topic", 8, "def", window, 25, 2, "tput", 0))
    expected.add(old_limit_cell("control-only", 8, "def", 262144, 25, 0, "tput", 0))
    expected.add(old_limit_cell("per-topic", 8, "def", 262144, 25, 0, "tput", 0))
    expected.add(old_limit_cell("control-only", 8, "def", 1048576, 25, 0, "tput", 0))
    assert len(expected) == 41
    for limit in (100, 250, 1000):
        for strategy in STRATEGY_CONFIGS:
            expected.add(old_limit_cell(strategy, 8, limit, "def", 25, 2, "tput", 0))
            expected.add(old_limit_cell(strategy, 8, limit, "def", 25, 5, "hol", 2000))
    assert len(expected) == 50
    for delay in (10, 50):
        expected.add(old_limit_cell("per-topic", 8, 100, "def", delay, 2, "tput", 0))
    assert len(expected) == 52
    assert cells("limits") == expected


def test_connlat_cells():
    assert cells("connlat") == {
        ("connlat", "router", config, "0", "conn", "", f"delay={delay}")
        for config in ("conn-tcp", "conn-tls", "conn-quic")
        for delay in (0, 25, 50, 100, 200)
    }


def test_plan_file_has_params_column_and_default_runs_flag(tmp_path):
    out = tmp_path / "plan.csv"
    subprocess.run(
        [
            "python3",
            str(PARALLEL / "03e_plan.py"),
            "--group",
            "1",
            "--phase",
            "limits",
            "--out",
            str(out),
        ],
        check=True,
        capture_output=True,
    )
    with open(out, newline="") as handle:
        reader = csv.DictReader(handle)
        rows = list(reader)
    assert reader.fieldnames == [*PLAN.FIELDS, "payload", "params"]
    assert len(rows) == 208
    assert all("," not in row["params"] for row in rows)
    printed = subprocess.run(
        [
            "python3",
            str(PARALLEL / "03e_plan.py"),
            "--group",
            "1",
            "--phase",
            "holsweep",
            "--default-runs",
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    assert printed.stdout.strip() == "4"


def dry_run(tmp_path, phase, **extra):
    bin_dir = tmp_path / "trap-bin"
    bin_dir.mkdir(exist_ok=True)
    for name in ("ssh", "scp", "gcloud"):
        stub = bin_dir / name
        stub.write_text(REMOTE_TRAP)
        stub.chmod(0o755)
    scratch = tmp_path / "scratch"
    scratch.mkdir(exist_ok=True)
    env = {
        "PATH": f"{bin_dir}:{os.environ['PATH']}",
        "HOME": str(tmp_path),
        "TMPDIR": str(scratch),
        "TRAP_LOG": str(tmp_path / "trap.log"),
        "GROUP": "1",
        "PHASE": phase,
        "DRY_RUN": "1",
        "RESULTS_OVERRIDE": str(tmp_path / "results"),
        **extra,
    }
    result = subprocess.run(
        ["bash", str(RUNNER)],
        env=env,
        capture_output=True,
        text=True,
        timeout=300,
        check=False,
    )
    assert result.returncode == 0, result.stderr[-2000:]
    assert not (tmp_path / "trap.log").exists()
    lines = []
    for line in result.stdout.splitlines():
        if not line.startswith("DRY #"):
            continue
        fields = dict(re.findall(r"(\w+)=(\[[^\]]*\]|\S+)", line))
        lines.append({key: value.strip("[]") for key, value in fields.items()})
    return result, lines


@pytest.mark.parametrize("phase", sorted(ROWS_PER_GROUP))
def test_dry_run_prints_every_row_and_touches_nothing(tmp_path, phase):
    result, lines = dry_run(tmp_path, phase)
    assert len(lines) == ROWS_PER_GROUP[phase]
    assert len({line["label"] for line in lines}) == len(lines)
    assert not (tmp_path / "results").exists()
    assert f"experiment={EXPERIMENT_DIRS[phase]} " in result.stdout
    assert f"results={tmp_path / 'results' / EXPERIMENT_DIRS[phase]} " in result.stdout
    plan_rows = {(row["mode"], str(row["loss"])) for row in PLAN.build(phase, 1, 1)}
    assert {(line["mode"], line["loss"]) for line in lines} == plan_rows
    for line in lines:
        assert line["label"].startswith(f"{phase}_{line['mode']}_")
        assert line["bench"].count("--url") == 1
        for flag in ("--qos", "--topics", "--rate", "--inflight", "--mode"):
            assert line["bench"].count(f"{flag} ") <= 1


def by_label(lines):
    return {re.sub(r"_run\d+$", "", line["label"]): line for line in lines}


def test_dry_run_holref_flags(tmp_path):
    _, lines = dry_run(tmp_path, "holref")
    seen = by_label(lines)
    assert len(seen) == 32
    qos1 = seen["holref_router_quic-ptopic_qos1_loss5pct"]
    assert qos1["bench"].endswith("--trace-dir /tmp/hol-traces --qos 1 --inflight 32")
    assert "--quic-delivery-strategy per-topic" in qos1["broker"]
    assert "--quic-stream-strategy per-topic" in qos1["bench"]
    assert qos1["quic_stats"] == "1" and qos1["delay_us"] == delay_us(25)
    qos0 = seen["holref_router_tcp_qos0_loss0pct"]
    assert qos0["bench"].endswith("--rate 500 --trace-dir /tmp/hol-traces --qos 0")
    assert qos0["quic_stats"] == "0" and "--inflight" not in qos0["bench"]
    for line in lines:
        assert "--mode hol-blocking --topics 8 " in line["bench"]
        assert (line["quic_stats"] == "1") == ("quic://" in line["bench"])


def test_dry_run_holsweep_holrto_holemqx_flags(tmp_path):
    _, sweep = dry_run(tmp_path, "holsweep")
    seen = by_label(sweep)
    cell = seen["holsweep_router_quic-ppub_topics32_holrate500_loss5pct"]
    assert "--topics 32 " in cell["bench"] and "--rate 500 " in cell["bench"]
    cell = seen["holsweep_router_tcp_topics8_holrate2000_loss1pct"]
    assert "--topics 8 " in cell["bench"] and "--rate 2000 " in cell["bench"]
    assert all("--qos" not in line["bench"] for line in sweep)
    _, rto = dry_run(tmp_path, "holrto")
    assert {(line["rto_min"], line["loss"]) for line in rto} == {
        ("default", "1"),
        ("default", "5"),
        ("50", "1"),
        ("50", "5"),
    }
    assert all(line["tcp_info"] == "1" for line in rto)
    assert all("mqtt://" in line["bench"] for line in rto)
    _, emqx = dry_run(tmp_path, "holemqx")
    seen = by_label(emqx)
    wildcard = seen["holemqx_router_emqx-substreams-wildcard_loss2pct"]
    assert wildcard["broker_kind"] == "emqx" and wildcard["broker"] == "emqx"
    assert "--hol-subscription-streams --hol-wildcard --mode" in wildcard["bench"]
    pertopic = seen["holemqx_router_mqtt5-pertopic_loss0pct"]
    assert pertopic["broker_kind"] == "mqtt5"
    assert "--quic-delivery-strategy per-topic" in pertopic["broker"]
    assert "--quic-stream-strategy control-only --mode" in pertopic["bench"]
    assert "--hol-subscription-streams" not in pertopic["bench"]
    assert (
        "--quic-delivery-strategy control-only"
        in (seen["holemqx_router_mqtt5-control_loss5pct"]["broker"])
    )


def test_dry_run_emqxpackets_flags(tmp_path):
    result, lines = dry_run(tmp_path, "emqxpackets")
    seen = by_label(lines)
    assert len(seen) == 18
    wildcard = seen["emqxpackets_router_mqtt5-pertopic-wildcard_loss1pct"]
    assert wildcard["broker_kind"] == "mqtt5" and wildcard["quic_stats"] == "1"
    assert "--quic-delivery-strategy per-topic" in wildcard["broker"]
    assert (
        "--quic-stream-strategy control-only --hol-wildcard --mode" in wildcard["bench"]
    )
    assert "--hol-subscription-streams" not in wildcard["bench"]
    emqx = seen["emqxpackets_router_emqx-substreams_loss5pct"]
    assert emqx["broker_kind"] == "emqx" and emqx["quic_stats"] == "0"
    assert "experiment=02s_emqxpackets_g1 " in result.stdout


def test_dry_run_throughput_flags(tmp_path):
    _, tput = dry_run(tmp_path, "tput")
    for line in tput:
        assert line["mode"] == "router" and line["delay_us"] == delay_us(10)
        assert "--qos 0 --publishers 16 --subscribers 8" in line["bench"]
        assert "--rate" not in line["bench"]
    _, method = dry_run(tmp_path, "tputmethod")
    assert Counter(line["mode"] for line in method) == {
        "legacy": 50,
        "tbf": 50,
        "single": 50,
    }


def test_dry_run_tputwindow_writes_complete_broker_config(tmp_path):
    _, lines = dry_run(tmp_path, "tputwindow")
    seen = by_label(lines)
    assert len(seen) == 36
    for label, line in seen.items():
        window = int(found(r"inflight(\d+)", label)[1])
        qos = found(r"_qos(\d)_", label)[1]
        path = Path(line["broker_config"])
        assert line["broker"] == f"--config /tmp/{path.name}"
        text = path.read_text()
        assert hashlib.sha256(text.encode()).hexdigest() == line["sha256"]
        config = json.loads(text)
        assert config["max_outbound_inflight"] == window
        assert config["bind_addresses"] == ["0.0.0.0:1883"]
        assert config["max_clients"] == 50000
        assert config["auth_config"]["allow_anonymous"] is True
        assert config["storage_config"]["backend"] == "Memory"
        assert config["tls_config"]["cert_file"] == "/opt/mqtt-certs/server.pem"
        assert config["tls_config"]["bind_addresses"] == ["0.0.0.0:8883", "[::]:8883"]
        assert config["quic_config"]["key_file"] == "/opt/mqtt-certs/server.key"
        assert config["quic_config"]["bind_addresses"] == ["0.0.0.0:14567"]
        assert config["server_delivery_strategy"] == "per_topic"
        assert f"--qos {qos} --publishers 16" in line["bench"]
        assert line["bench"].endswith("--inflight 64")
    assert {
        json.loads(Path(line["broker_config"]).read_text())["max_outbound_inflight"]
        for line in lines
    } == {64, 256, 1024}


def test_broker_fixed_flags_match_start_broker():
    runner = RUNNER.read_text()
    fixed = found(r'^BROKER_FIXED="([^"]+)"$', runner, re.M)[1]
    assert f"mqttv5 broker {fixed} \\" in (PARALLEL / "common_parallel.sh").read_text()


def test_broker_config_rejects_flags_it_does_not_model(tmp_path):
    result = subprocess.run(
        [
            "python3",
            str(PARALLEL / "broker_config.py"),
            "--max-outbound-inflight",
            "256",
            "--out",
            str(tmp_path / "broker.json"),
            "--allow-anonymous",
            "--host",
            "0.0.0.0:1883",
            "--storage-backend",
            "memory",
            "--max-clients",
            "50000",
            "--quic-delivery-strategy",
            "control-only",
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode != 0
    assert not (tmp_path / "broker.json").exists()


def test_dry_run_limits_and_connlat_flags(tmp_path):
    _, limits = dry_run(tmp_path, "limits")
    seen = by_label(limits)
    assert len(seen) == 52
    cell = seen["limits_router_quic-ppub_topics8_streams25_delay25_loss2pct"]
    assert cell["broker"].endswith(
        "--quic-delivery-strategy per-publish --quic-max-streams 25"
    )
    assert cell["bench"].endswith(
        "--quic-stream-strategy per-publish --quic-max-streams 25 --mode throughput"
        " --duration 60 --warmup 5 --payload-size 256 --publishers 1 --topics 8"
        " --subscribers 1 --inflight 64"
    )
    cell = seen["limits_router_quic-ptopic_topics1_window1048576_delay25_loss2pct"]
    assert cell["broker"].endswith("per-topic --quic-stream-window 1048576")
    assert "--quic-max-streams" not in cell["bench"] and "--topics 1 " in cell["bench"]
    cell = seen["limits_router_quic-ctl_topics8_streams100_delay50_loss2pct"]
    assert cell["delay_us"] == delay_us(50)
    cell = seen[
        "limits_router_quic-ctl_topics8_streams250_delay25_holrate2000_loss5pct"
    ]
    assert "--mode hol-blocking --topics 8 " in cell["bench"]
    assert "--rate 2000 " in cell["bench"] and "--quic-max-streams 250" in cell["bench"]
    assert all(line["quic_stats"] == "1" for line in limits)
    _, connlat = dry_run(tmp_path, "connlat")
    seen = by_label(connlat)
    assert seen["connlat_router_conn-tcp_delay0_loss0pct"]["delay_us"] == "0"
    assert seen["connlat_router_conn-tcp_delay0_loss0pct"]["broker"].strip() == ""
    tls = seen["connlat_router_conn-tls_delay200_loss0pct"]
    assert tls["delay_us"] == delay_us(200) and "--quic-host" not in tls["broker"]
    assert "--tls-cert" in tls["broker"]
    quic = seen["connlat_router_conn-quic_delay25_loss0pct"]
    assert "--quic-host 0.0.0.0:14567" in quic["broker"]
    assert quic["bench"] == (
        f"--url quic://{BROKER_IP}:14567"
        " --ca-cert /opt/mqtt-certs/ca.pem --mode connections --concurrency 1"
        " --duration 30"
    )


def test_dry_run_capped_and_paced_switch_to_revision_results(tmp_path):
    for phase, directory, rows in (
        ("capped", "03f_capped_g1", 108),
        ("paced", "03g_paced_g1", 36),
    ):
        old, old_lines = dry_run(tmp_path, phase)
        assert f"results={EXPERIMENTS / 'results-v5' / directory} " in old.stdout
        assert "binary_sha=dry-run" not in old.stdout
        new, new_lines = dry_run(tmp_path, phase, REVISION="1")
        assert f"results={tmp_path / 'results' / directory} " in new.stdout
        assert "binary_sha=dry-run" in new.stdout
        assert len(new_lines) == rows
        assert sorted(line["label"] for line in old_lines) == sorted(
            line["label"] for line in new_lines
        )


def test_revision_capped_requires_build_sha(mock):
    tmp_path, env = mock
    result = harness.run("03e_single_segment.sh", env, PHASE="capped", REVISION="1")
    assert result.returncode != 0 and "REVISION_BUILD_SHA" in result.stderr
    assert not (tmp_path / "ssh.log").exists()


def manifest(tmp_path, directory):
    with open(tmp_path / "results" / directory / "manifest.csv", newline="") as handle:
        return list(csv.DictReader(handle))


def run_phase(env, phase):
    result = harness.run(
        "03e_single_segment.sh",
        env,
        PHASE=phase,
        REVISION_BUILD_SHA=SHA,
        RUNS_OVERRIDE="1",
    )
    assert result.returncode == 0, result.stderr[-3000:]
    return result


def test_holrto_sets_floor_before_broker_start_and_samples_tcp_info(mock):
    tmp_path, env = mock
    run_phase(env, "holrto")
    rows = manifest(tmp_path, "02l_holrto_g1")
    assert len(rows) == 4
    assert {(row["params"], row["loss"]) for row in rows} == {
        ("rto=default", "1"),
        ("rto=default", "5"),
        ("rto=50", "1"),
        ("rto=50", "5"),
    }
    assert all(row["tcp_info"] == "1" and row["binary_sha"] == SHA for row in rows)
    final, benches = harness.replay(harness.events(tmp_path))
    assert len(benches) == 4
    floors = sorted(str(bench["rto"]) for bench in benches)
    assert floors == ["50", "50", "None", "None"]
    for bench in benches:
        assert bench["broker"] and bench["sampler"]
        assert bench["start_rto"] == bench["rto"]
    assert final["rto"] is None and not final["broker"]
    out = tmp_path / "results" / "02l_holrto_g1"
    for row in rows:
        assert (out / f"{row['label']}_tcp_info.csv").exists()


def test_holemqx_starts_the_right_broker_for_each_arm(mock):
    tmp_path, env = mock
    stub = tmp_path / "bin" / "ssh"
    stub.write_text(harness.SSH_STUB.replace('    *"rto_min.sh apply"*', EMQX_CASES))
    run_phase(env, "holemqx")
    rows = manifest(tmp_path, "02m_holemqx_g1")
    assert len(rows) == 20
    assert Counter(row["broker_kind"] for row in rows) == {"emqx": 12, "mqtt5": 8}
    log = (tmp_path / "ssh.log").read_text().splitlines()
    kinds = []
    current = None
    for line in log:
        if "systemctl start emqx" in line:
            current = "emqx"
        elif "systemctl stop emqx" in line:
            current = None if current == "emqx" else current
        elif "nohup mqttv5 broker" in line:
            current = "mqtt5"
        elif "pkill -f '[m]qttv5 broker'" in line and "for _ in" in line:
            current = None if current == "mqtt5" else current
        elif "mqttv5 bench --url" in line:
            kinds.append((current, "--hol-subscription-streams" in line))
    assert Counter(kinds) == {
        ("emqx", False): 4,
        ("emqx", True): 8,
        ("mqtt5", False): 8,
    }
    assert any("systemctl stop emqx" in line for line in log[-6:])


def test_tputwindow_uploads_config_before_broker_start(mock):
    tmp_path, env = mock
    run_phase(env, "tputwindow")
    rows = manifest(tmp_path, "03m_tputwindow_g1")
    assert len(rows) == 36
    out = tmp_path / "results" / "03m_tputwindow_g1"
    for row in rows:
        window = params_of(row)["inflight"]
        local = out / f"broker_{row['config']}_inflight{window}.json"
        text = local.read_text()
        assert json.loads(text)["max_outbound_inflight"] == int(window)
        assert hashlib.sha256(text.encode()).hexdigest() == row["broker_config_sha"]
        assert row["broker_flags"] == f"--config /tmp/{local.name}"
        assert f"--qos {params_of(row)['qos']} " in row["bench_args"]
    log = (tmp_path / "ssh.log").read_text().splitlines()
    uploads = [i for i, line in enumerate(log) if "cat > /tmp/broker_" in line]
    starts = [i for i, line in enumerate(log) if "nohup mqttv5 broker" in line]
    assert len(uploads) == len(starts) == 36
    for upload, start in zip(uploads, starts):
        assert upload < start
        name = found(r"cat > (/tmp/\S+\.json)", log[upload])[1]
        assert f"--config {name}" in log[start]


def test_limits_collects_broker_quic_stats_and_connlat_runs_pub_only(mock):
    tmp_path, env = mock
    run_phase(env, "limits")
    rows = manifest(tmp_path, "04c_limits_g1")
    assert len(rows) == 52
    assert all(row["quic_stats"] == "1" for row in rows)
    events = harness.events(tmp_path)
    starts = [event[1] for event in events if event[0] == "start"]
    assert len(starts) == 52
    assert all("MQTT5_QUIC_STATS_DIR=/tmp/quic-stats " in start for start in starts)
    assert sum(1 for event in events if event[0] == "subbench") == 43
    for row in rows:
        streams = params_of(row).get("streams")
        if streams:
            assert f"--quic-max-streams {streams}" in row["broker_flags"]
            assert f"--quic-max-streams {streams}" in row["bench_args"]
    run_phase(env, "connlat")
    rows = manifest(tmp_path, "01b_connlat_g1")
    assert len(rows) == 15
    assert {row["delay_us"] for row in rows} == {
        "0",
        delay_us(25),
        delay_us(50),
        delay_us(100),
        delay_us(200),
    }
    events = harness.events(tmp_path)
    assert sum(1 for event in events if event[0] == "subbench") == 43
    connects = [
        event[1]
        for event in events
        if event[0] == "bench" and "--mode connections" in event[1]
    ]
    assert len(connects) == 15
    delays = {event[2] for event in events if event[0] == "router" and event[2]}
    assert {"0", delay_us(25), delay_us(50), delay_us(100), delay_us(200)} <= delays


def test_revision_capped_writes_rated_manifest_under_revision_results(mock):
    tmp_path, env = mock
    result = harness.run(
        "03e_single_segment.sh",
        env,
        PHASE="capped",
        REVISION="1",
        REVISION_BUILD_SHA=SHA,
        RUNS_OVERRIDE="1",
    )
    assert result.returncode == 0, result.stderr[-3000:]
    rows = manifest(tmp_path, "03f_capped_g1")
    assert len(rows) == 36
    assert (tmp_path / "results" / "03f_capped_g1" / "plan_capped_n1.csv").exists()
    for row in rows:
        assert row["binary_sha"] == SHA and row["mode"] == "router"
        assert row["label"] == (
            f"capped_router_{row['config']}_r{row['rate']}_loss{row['loss']}pct_run1"
        )
        assert (f"--rate {row['rate']}" in row["bench_args"]) == (row["rate"] != "0")


def test_holpayload_cells_mirror_payload_on_the_router():
    old = {
        (row["config"], str(row["loss"]), str(row["payload"]))
        for row in PLAN.build("payload", 1, 1)
    }
    assert len(old) == 48
    assert {row["mode"] for row in PLAN.build("payload", 1, 1)} == {"single"}
    assert cells("holpayload") == {
        ("holpayload", "router", config, loss, "hol", size, "")
        for config, loss, size in old
    }


def test_only_tputmethod_and_payload_leave_the_router_mode():
    for phase in ROWS_PER_GROUP:
        modes = {row["mode"] for row in PLAN.build(phase, 1, 1)}
        if phase == "tputmethod":
            assert modes == {"legacy", "tbf", "single"}
        else:
            assert modes == {"router"}


def test_sweeppackets_cells_repeat_measured_per_topic_cases():
    measured = {
        (config, loss, params) for _, _, config, loss, _, _, params in cells("holsweep")
    }
    captured = {
        (config, loss, params)
        for _, _, config, loss, _, _, params in cells("sweeppackets")
    }
    reference = {
        ("quic-ptopic", "2", "topics=8;holrate=500"),
        ("quic-ptopic", "5", "topics=8;holrate=500"),
    }
    assert len(captured) == 8
    assert captured - measured == reference


def test_payloadpackets_runs_4kb_five_times_as_often():
    rows = PLAN.build("payloadpackets", 1, 1)
    runs = {}
    for row in rows:
        runs.setdefault(row["payload"], []).append(row["run"])
    assert {size: sorted(numbers) for size, numbers in runs.items()} == {
        64: [1, 2, 3],
        1024: [1, 2, 3],
        4096: list(range(1, 16)),
    }
    assert {row["config"] for row in rows} == {"quic-ptopic"}


def test_holgrid_crosses_sizes_and_rates_without_the_largest_load():
    grid = {
        (size, rate) for size in (64, 256, 1024, 4096) for rate in (31, 125, 500, 2000)
    } - {(4096, 2000)}
    assert len(grid) == 15
    assert cells("holgrid") == {
        ("holgrid", "router", config, str(loss), "hol", str(size), f"holrate={rate}")
        for size, rate in grid
        for loss in (1, 5)
        for config in ("quic-ctl", "quic-ptopic", "quic-ppub")
    }


def test_dry_run_holgrid_sets_size_and_rate_independently(tmp_path):
    result, lines = dry_run(tmp_path, "holgrid")
    seen = by_label(lines)
    assert len(seen) == 90
    for label, line in seen.items():
        rate = int(found(r"_holrate(\d+)_", label)[1])
        size = int(found(r"_p(\d+)_", label)[1])
        assert f"--payload-size {size} --rate {rate} " in line["bench"]
        assert line["mode"] == "router" and line["delay_us"] == delay_us(25)
    assert "holgrid_router_quic-ptopic_holrate500_p4096_loss1pct" in seen
    assert "holgrid_router_quic-ctl_holrate500_p64_loss5pct" in seen
    assert "experiment=02t_holgrid_g1 " in result.stdout


def test_dry_run_holpayload_keeps_the_byte_rate(tmp_path):
    result, lines = dry_run(tmp_path, "holpayload")
    seen = by_label(lines)
    assert len(seen) == 48
    for label, line in seen.items():
        size = int(found(r"_p(\d+)_", label)[1])
        assert f"--payload-size {size} --rate {128000 // size} " in line["bench"]
        assert line["mode"] == "router" and line["delay_us"] == delay_us(25)
    assert "holpayload_router_quic-ppub_p4096_loss5pct" in seen
    assert "experiment=02n_holpayload_g1 " in result.stdout


SUMMARIES = {
    "holref": (160, 32, 14400),
    "holsweep": (256, 64, 23040),
    "holrto": (20, 4, 1800),
    "holemqx": (100, 20, 9000),
    "holpayload": (240, 48, 21600),
    "tput": (175, 35, 15750),
    "tputmethod": (150, 30, 13500),
    "tputwindow": (180, 36, 16200),
    "limits": (208, 52, 18720),
    "connlat": (75, 15, 3375),
}


@pytest.mark.parametrize("phase", sorted(SUMMARIES))
def test_dry_run_summary_line(tmp_path, phase):
    result, _ = dry_run(tmp_path, phase)
    rows, distinct, seconds = SUMMARIES[phase]
    assert (
        f"DRY SUMMARY phase={phase} group=1 rows={rows} cells={distinct}"
        f" estimated_seconds={seconds} estimated_hours={seconds / 3600:.1f}\n"
    ) in result.stdout
