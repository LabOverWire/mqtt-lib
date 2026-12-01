import csv
import os
import re
import subprocess
from pathlib import Path

import pytest

EXPERIMENTS = Path(__file__).resolve().parent.parent
PARALLEL = EXPERIMENTS / "parallel"
GROUP_ENV = dict(
    re.findall(r'^([A-Z_]+)="([^"]*)"$', (PARALLEL / "group1.env").read_text(), re.M)
)
BROKER_HOST = GROUP_ENV["BROKER_SSH_IP"]
PUB_HOST = GROUP_ENV["PUB_IP"]
SUB_HOST = GROUP_ENV["SUB_IP"]
ROUTER_HOST = GROUP_ENV["ROUTER_IP"]
TPUT_DELAY_US = str(10_000 - int(GROUP_ENV["ROUTER_HOP_US"]))
SHA = "f" * 64

SSH_STUB = r"""#!/usr/bin/env bash
args=("$@")
i=0
dest=""
while [ "$i" -lt "${#args[@]}" ]; do
    case "${args[$i]}" in
        -i|-o) i=$((i + 2)) ;;
        -A|-q) i=$((i + 1)) ;;
        *) dest="${args[$i]}"; i=$((i + 1)); break ;;
    esac
done
cmd="${args[*]:$i}"
printf '%s\t%s\n' "${dest#*@}" "$cmd" >> "$MOCK_LOG"
case "$cmd" in
    *"tar -xzmf"*) cat > /dev/null ;;
esac
case "$cmd" in
    *"rto_min.sh apply"*) [ -z "${MOCK_RTO_FAIL:-}" ] || exit 1 ;;
    *'echo $!'*) echo 4242 ;;
    *" bench "*) printf '{"results": {"topics": [], "throughput_avg": 100.0}, "pad": "%0300d"}\n' 0 ;;
    *"router_ingress_count.sh"*)
        n=$(cat "$MOCK_DIR/ingress" 2>/dev/null || echo 0)
        n=$((n + 500))
        echo "$n" > "$MOCK_DIR/ingress"
        echo "$n" ;;
    *sha256sum*) echo "$MOCK_SHA" ;;
    *"stat -c%s"*) echo 1000 ;;
esac
exit 0
"""

SCP_STUB = r"""#!/usr/bin/env bash
dest="${*: -1}"
printf 'scp\t%s\n' "$*" >> "$MOCK_LOG"
case "$dest" in
    *.json) printf '{"results": {"topics": [], "throughput_avg": 100.0}, "pad": "%0300d"}\n' 0 > "$dest" ;;
    *) echo x > "$dest" ;;
esac
"""

GCLOUD_STUB = """#!/usr/bin/env bash
echo HEALTHY
"""

SLEEP_STUB = """#!/usr/bin/env bash
exit 0
"""


@pytest.fixture
def mock(tmp_path):
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir()
    for name, body in (
        ("ssh", SSH_STUB),
        ("scp", SCP_STUB),
        ("gcloud", GCLOUD_STUB),
        ("sleep", SLEEP_STUB),
    ):
        stub = bin_dir / name
        stub.write_text(body)
        stub.chmod(0o755)
    env = {
        "PATH": f"{bin_dir}:{os.environ['PATH']}",
        "HOME": str(tmp_path),
        "GROUP": "1",
        "GCP_PROJECT": "mock",
        "GCP_ACCOUNT": "mock",
        "MOCK_LOG": str(tmp_path / "ssh.log"),
        "MOCK_DIR": str(tmp_path),
        "MOCK_SHA": SHA,
        "RESULTS_OVERRIDE": str(tmp_path / "results"),
        "RUNS_OVERRIDE": "2",
    }
    return tmp_path, env


def run(script, env, **extra):
    full = {**env, **extra}
    return subprocess.run(
        ["bash", str(PARALLEL / script)],
        env=full,
        capture_output=True,
        text=True,
        timeout=300,
        check=False,
    )


def events(tmp_path):
    log = tmp_path / "ssh.log"
    out = []
    for line in log.read_text().splitlines() if log.exists() else []:
        host, _, cmd = line.partition("\t")
        if host == "scp":
            continue
        if host == BROKER_HOST:
            if "pkill -f '[m]qttv5 broker'" in cmd and "for _ in" in cmd:
                out.append(("stop",))
            elif "nohup mqttv5 broker" in cmd:
                out.append(("start", cmd))
            elif m := re.search(r"netem/apply\.sh (\S+) (\S+)", cmd):
                out.append(("netem", m[2]))
            elif "netem/clear.sh" in cmd:
                out.append(("netem", None))
            elif m := re.search(r"rto_min\.sh apply \S+ (\S+)", cmd):
                out.append(("rto", m[1]))
            elif "rto_min.sh restore" in cmd:
                out.append(("rto", None))
            elif "tcp_info_sampler.sh" in cmd:
                out.append(("sampler",))
        elif host == PUB_HOST and " bench " in cmd:
            out.append(("bench", cmd))
        elif host == SUB_HOST and " bench " in cmd:
            out.append(("subbench", cmd))
        elif host == ROUTER_HOST and (
            m := re.search(r"router_loss\.sh (\S+)(?: (\S+))?", cmd)
        ):
            out.append(("router", m[1], m[2]))
    return out


def replay(evts):
    state = {
        "broker": False,
        "netem": None,
        "rto": None,
        "sampler": False,
        "start_rto": None,
    }
    benches = []
    for evt in evts:
        kind = evt[0]
        if kind == "stop":
            state.update(broker=False, sampler=False)
        elif kind == "start":
            state.update(
                broker=True,
                start_rto=state["rto"],
                netem_at_start=state["netem"],
                flags=evt[1],
            )
        elif kind == "netem":
            state["netem"] = evt[1]
        elif kind == "rto":
            state["rto"] = evt[1]
        elif kind == "sampler":
            state["sampler"] = state["broker"]
        elif kind == "bench":
            benches.append({**state, "args": evt[1]})
    return state, benches


def test_tail_applies_and_restores_rto_min_around_each_run(mock):
    tmp_path, env = mock
    result = run("02h_hol_tail_revision.sh", env)
    assert result.returncode == 0, result.stderr
    final, benches = replay(events(tmp_path))
    expected = [
        ("5", None),
        ("5", "50"),
        ("1", None),
        ("1", "50"),
        ("5", "50"),
        ("5", None),
        ("1", "50"),
        ("1", None),
    ]
    assert [(b["netem"], b["rto"]) for b in benches] == expected
    for bench in benches:
        assert bench["broker"]
        assert bench["sampler"]
        assert bench["start_rto"] == bench["rto"]
        assert bench["netem_at_start"] is None
        assert "--qos 0" in bench["args"] and "--payload-size 256" in bench["args"]
    assert final["rto"] is None and final["netem"] is None and not final["broker"]
    out = tmp_path / "results" / "02h_hol_tail"
    assert (out / "tcp_rto50_loss5pct_run2_tcp_info.csv").exists()
    assert (out / "tcp_rtodefault_loss1pct_run1.json").stat().st_size > 0


def test_tail_failed_rto_apply_restores_everything(mock):
    tmp_path, env = mock
    result = run("02h_hol_tail_revision.sh", env, MOCK_RTO_FAIL="1")
    assert result.returncode != 0
    final, benches = replay(events(tmp_path))
    assert [(b["netem"], b["rto"]) for b in benches] == [("5", None)]
    assert final["rto"] is None and final["netem"] is None and not final["broker"]
    assert events(tmp_path)[-1] == ("netem", None)


def test_payload_phase_runs_per_packet_cells_with_each_payload(mock):
    tmp_path, env = mock
    result = run(
        "03e_single_segment.sh",
        env,
        PHASE="payload",
        REVISION_BUILD_SHA=SHA,
        RUNS_OVERRIDE="1",
    )
    assert result.returncode == 0, result.stderr[-2000:]
    out = tmp_path / "results" / "03j_payload_g1"
    with open(out / "manifest.csv", newline="") as handle:
        rows = list(csv.DictReader(handle))
    assert len(rows) == 48
    seen = set()
    for row in rows:
        match = re.search(r"--payload-size (\d+)", row["bench_args"])
        assert match is not None
        size = match[1]
        assert row["bench_args"].count("--payload-size") == 1
        assert row["bench_args"].count("--rate") == 1
        assert f"--rate {500 * 256 // int(size)}" in row["bench_args"]
        assert row["label"] == (
            f"payload_single_{row['config']}_p{size}_loss{row['loss']}pct_run1"
        )
        assert row["mode"] == "single" and row["workload"] == "hol"
        assert "--mode hol-blocking" in row["bench_args"]
        assert "--qos" not in row["bench_args"] or "--qos 0" in row["bench_args"]
        seen.add((row["config"], size, row["loss"]))
    assert len(seen) == 48
    assert {s for _, s, _ in seen} == {"64", "256", "1024", "4096"}
    assert {loss for _, _, loss in seen} == {"0", "1", "5"}
    evts = events(tmp_path)
    starts = [i for i, e in enumerate(evts) if e[0] == "start"]
    benches = [i for i, e in enumerate(evts) if e[0] == "bench"]
    assert len(benches) == 48
    for prev, cur in zip(benches, benches[1:]):
        assert any(prev < s < cur for s in starts)
    assert (out / "plan_payload_n1.csv").exists()


def test_payload_phase_keeps_existing_phase_labels(mock):
    tmp_path, env = mock
    result = run(
        "03e_single_segment.sh",
        env,
        PHASE="qos1",
        REVISION_BUILD_SHA=SHA,
        RUNS_OVERRIDE="1",
    )
    assert result.returncode == 0, result.stderr[-2000:]
    out = tmp_path / "results" / "03i_qos1_g1"
    with open(out / "manifest.csv", newline="") as handle:
        rows = list(csv.DictReader(handle))
    assert all(
        row["label"] == f"qos1_router_{row['config']}_loss{row['loss']}pct_run1"
        for row in rows
    )
    assert all("--payload-size 256" in row["bench_args"] for row in rows)


def test_qos1_hol_requires_subscribing_bench(mock):
    tmp_path, env = mock
    result = run("02f_qos1_revision.sh", env)
    assert result.returncode != 0
    assert "HOL_QOS1_BENCH" in result.stderr
    assert not (tmp_path / "ssh.log").exists()


def test_qos1_hol_uses_given_bench_and_qos1(mock):
    tmp_path, env = mock
    result = run(
        "02f_qos1_revision.sh",
        env,
        HOL_QOS1_BENCH="/opt/mqtt-bin/mqttv5-subqos",
        LOSSES_OVERRIDE="2",
        TRANSPORTS_OVERRIDE="quic-control",
    )
    assert result.returncode == 0, result.stderr
    _, benches = replay(events(tmp_path))
    assert len(benches) == 2
    for bench in benches:
        assert "/opt/mqtt-bin/mqttv5-subqos bench" in bench["args"]
        assert "--qos 1" in bench["args"] and "--inflight 32" in bench["args"]
        assert bench["netem"] == "2" and "control-only" in bench["flags"]


def test_results_guard_refuses_results_v5(mock):
    tmp_path, env = mock
    target = EXPERIMENTS / "results-v5" / "guard-probe-should-not-exist"
    result = run(
        "03e_single_segment.sh",
        env,
        PHASE="payload",
        REVISION_BUILD_SHA=SHA,
        RESULTS_OVERRIDE=str(target),
    )
    assert result.returncode != 0
    assert "refusing" in result.stderr
    assert not target.exists()
    assert not (tmp_path / "ssh.log").exists()


def test_exp3_qos1_phase_plans_controls_and_sets_qos(mock):
    tmp_path, env = mock
    result = run(
        "03e_single_segment.sh",
        env,
        PHASE="qos1",
        REVISION_BUILD_SHA=SHA,
        RUNS_OVERRIDE="1",
    )
    assert result.returncode == 0, result.stderr[-2000:]
    out = tmp_path / "results" / "03i_qos1_g1"
    with open(out / "manifest.csv", newline="") as handle:
        rows = list(csv.DictReader(handle))
    assert len(rows) == 30
    for row in rows:
        assert row["mode"] == "router" and row["delay_us"] == TPUT_DELAY_US
        want = "--qos 1" if row["config"].endswith("-q1") else "--qos 0"
        assert want in row["bench_args"]
        assert ("--qos 0" in row["bench_args"]) != ("--qos 1" in row["bench_args"])
    evts = events(tmp_path)
    subbenches = [e for e in evts if e[0] == "subbench"]
    assert len(subbenches) == 30
    for i, evt in enumerate(evts):
        if evt[0] == "start":
            before = [e for e in evts[:i] if e[0] in ("router", "netem")][-2:]
            assert before[0] == ("netem", None)
            assert before[1][0] == "router" and before[1][2] == TPUT_DELAY_US
    assert (out / "plan_qos1_n1.csv").exists()


def test_exp3_qos1_phase_requires_build_sha_and_checks_binary(mock):
    tmp_path, env = mock
    missing = run("03e_single_segment.sh", env, PHASE="qos1")
    assert missing.returncode != 0 and "REVISION_BUILD_SHA" in missing.stderr
    mismatch = run(
        "03e_single_segment.sh", env, PHASE="qos1", REVISION_BUILD_SHA="0" * 64
    )
    assert mismatch.returncode != 0
    assert "PREFLIGHT FAILED at 'binary'" in mismatch.stderr
    assert not any(e[0] == "subbench" for e in events(tmp_path))


IP_STUB = r"""#!/usr/bin/env bash
printf '%s\n' "$*" >> "$MOCK_LOG"
case "$*" in
    "route show exact"*) printf '%s' "${MOCK_EXISTING:-}"; [ -z "${MOCK_EXISTING:-}" ] || echo ;;
    "route get"*) echo "10.138.0.22 via 10.138.0.1 dev ens4 src 10.138.0.21 uid 0" ;;
esac
"""


def rto_min(tmp_path, *args, existing=""):
    stub = tmp_path / "bin" / "ip"
    stub.parent.mkdir(exist_ok=True)
    stub.write_text(IP_STUB)
    stub.chmod(0o755)
    env = {
        "PATH": f"{stub.parent}:{os.environ['PATH']}",
        "MOCK_LOG": str(tmp_path / "ip.log"),
        "MOCK_EXISTING": existing,
        "RTO_STATE_DIR": str(tmp_path),
    }
    script = EXPERIMENTS / "netem" / "rto_min.sh"
    subprocess.run(
        ["bash", str(script), *args],
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    return [
        line
        for line in (tmp_path / "ip.log").read_text().splitlines()
        if not line.startswith("route show")
    ]


def test_rto_min_adds_host_route_and_deletes_it(tmp_path):
    rto_min(tmp_path, "apply", "10.138.0.22", "50")
    rto_min(
        tmp_path,
        "apply",
        "10.138.0.22",
        "50",
        existing="10.138.0.22 via 10.138.0.1 dev ens4 rto_min lock 50ms",
    )
    log = rto_min(tmp_path, "restore", "10.138.0.22")
    assert log == [
        "route get 10.138.0.22",
        "route replace 10.138.0.22/32 via 10.138.0.1 dev ens4 rto_min 50ms",
        "route flush cache",
        "route get 10.138.0.22",
        "route replace 10.138.0.22/32 via 10.138.0.1 dev ens4 rto_min 50ms",
        "route flush cache",
        "route del 10.138.0.22/32",
        "route flush cache",
    ]
    assert not (tmp_path / "rto_min_10.138.0.22.saved").exists()


def test_rto_min_restores_preexisting_route(tmp_path):
    existing = "10.138.0.22 via 10.138.0.1 dev ens4 mtu 1400"
    rto_min(tmp_path, "apply", "10.138.0.22", "50", existing=existing)
    log = rto_min(tmp_path, "restore", "10.138.0.22")
    assert log[-2:] == [f"route replace {existing}", "route flush cache"]


def test_rto_min_restore_without_apply_changes_nothing(tmp_path):
    log = rto_min(tmp_path, "restore", "10.138.0.22")
    assert log == ["route flush cache"]
