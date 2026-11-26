import csv
import json
import subprocess
import sys
from pathlib import Path

import numpy as np

EXPERIMENTS = Path(__file__).resolve().parent.parent
SCRIPT = EXPERIMENTS / "analysis" / "tail_rto_correlation.py"
PARSER = EXPERIMENTS / "monitor" / "tcp_info_parse.awk"
SAMPLER_HEADER = (
    "timestamp_ns,local,peer,rto_ms,rtt_ms,rttvar_ms,cwnd,ssthresh,unacked,retrans_cur,retrans_total,lost,"
    "backoff,bytes_sent,bytes_retrans,segs_out,data_segs_out,delivered,tcp_timeouts,tcp_loss_probes,"
    "tcp_fast_retrans,tcp_spurious_rtos,tcp_lost_retransmit"
)
T0 = 1_800_000_000_000_000_000
STALLS_S = (8.0, 12.0, 16.0, 21.0)
NS = 1_000_000_000


def write_run(directory, label, rto_ms, skew_ns, seed):
    rng = np.random.default_rng(seed)
    base_ms = 25.0
    messages = []
    per_topic = {topic: [] for topic in range(8)}
    for i in range(int(25 * 500)):
        publish = T0 + i * 2_000_000
        topic = i % 8
        t_s = (publish - T0) / NS
        latency_ms = base_ms + rng.uniform(0, 1.0)
        for stall in STALLS_S:
            if stall <= t_s < stall + rto_ms / 1000:
                latency_ms = base_ms + (stall + rto_ms / 1000 - t_s) * 1000
        receive = publish + int(latency_ms * 1e6)
        messages.append((topic, i, publish, receive, int(latency_ms * 1000)))
        if t_s >= 5:
            per_topic[topic].append(latency_ms * 1000)
    with open(directory / f"{label}_messages.csv", "w", newline="") as handle:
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
        for m in messages:
            writer.writerow([*m, 0, 0])
    topics = [
        {
            "topic": f"bench/hol/{t}",
            "messages": len(v),
            "p99_us": float(np.percentile(v, 99)),
        }
        for t, v in per_topic.items()
    ]
    (directory / f"{label}.json").write_text(
        json.dumps({"results": {"topics": topics}})
    )
    timeouts = 0
    retrans = 0
    with open(directory / f"{label}_tcp_info.csv", "w") as handle:
        handle.write(SAMPLER_HEADER + "\n")
        for k in range(250):
            ts = T0 + k * NS // 10 + skew_ns
            t_s = k / 10
            fired = any(stall < t_s <= stall + 0.1 for stall in STALLS_S)
            timeouts += int(fired)
            retrans += 2
            backoff = 1 if fired else 0
            sub = f"{ts},10.138.0.21:1883,10.138.0.22:40002,{rto_ms + 25},25,5,10,7,3,1,{retrans},1,{backoff},{k * 100000},0,0,0,0"
            pub = f"{ts},10.138.0.21:1883,10.138.0.22:40001,{rto_ms + 25},25,5,10,7,0,0,0,0,0,{k * 10},0,0,0,0"
            counters = f"{timeouts},0,{retrans},0,0"
            handle.write(f"{sub},{counters}\n{pub},{counters}\n")


def run_analysis(directory, runs_csv):
    out = subprocess.run(
        [
            sys.executable,
            "-I",
            str(SCRIPT),
            str(directory),
            "--runs-csv",
            str(runs_csv),
        ],
        check=True,
        capture_output=True,
        text=True,
    )
    return {(e["rto_min"], e["loss"]): e for e in json.loads(out.stdout)}


def test_intervention_and_correlation(tmp_path):
    for run in range(1, 6):
        write_run(tmp_path, f"tcp_rtodefault_loss5pct_run{run}", 200, 10_000_000, run)
        write_run(tmp_path, f"tcp_rto50_loss5pct_run{run}", 50, -10_000_000, 100 + run)
    summary = run_analysis(tmp_path, tmp_path / "runs.csv")
    default = summary[("default", "5")]
    lowered = summary[("50", "5")]
    assert default["runs"] == 5 and lowered["runs"] == 5
    assert default["median_p99_ms"] > 150
    assert lowered["median_p99_ms"] < 75
    assert lowered["p_vs_default"] < 0.01
    assert default["rto_ms_median"] == 225
    assert lowered["rto_ms_median"] == 75
    assert default["tail_rto_overlap"] == 1.0
    assert default["rest_rto_overlap"] < 0.15
    assert default["rto_lift"] > 5
    with open(tmp_path / "runs.csv", newline="") as handle:
        rows = list(csv.DictReader(handle))
    assert {r["subscriber_peer"] for r in rows} == {"10.138.0.22:40002"}
    assert {r["messages"] for r in rows} == {"10000"}


def test_overlap_requires_rto_event(tmp_path):
    write_run(tmp_path, "tcp_rtodefault_loss1pct_run1", 200, 0, 7)
    sampler = tmp_path / "tcp_rtodefault_loss1pct_run1_tcp_info.csv"
    lines = sampler.read_text().splitlines()
    cleared = [lines[0]]
    for line in lines[1:]:
        fields = line.split(",")
        fields[12] = "0"
        fields[18] = "0"
        cleared.append(",".join(fields))
    sampler.write_text("\n".join(cleared) + "\n")
    summary = run_analysis(tmp_path, tmp_path / "runs.csv")
    entry = summary[("default", "1")]
    assert entry["tail_rto_overlap"] == 0.0
    assert entry["rto_lift"] is None


SS_OUTPUT = (
    "0      0      10.138.0.21:1883   10.138.0.22:40002\n"
    "\t cubic wscale:7,7 rto:228 rtt:26.1/3.2 ato:40 mss:1448 cwnd:12 ssthresh:9 bytes_sent:987654 "
    "bytes_retrans:4344 segs_out:900 data_segs_out:880 unacked:4 retrans:1/37 lost:2 backoff:1 delivered:850\n"
    "0      0      10.138.0.21:1883   10.138.0.22:40001\n"
    "\t cubic wscale:7,7 rto:226 rtt:25.5/1.1 ato:40 mss:1448 cwnd:10 bytes_sent:1200 segs_out:40 data_segs_out:3\n"
)
NETSTAT = (
    "TcpExt: SyncookiesSent TCPTimeouts TCPLossProbes TCPFastRetrans TCPSpuriousRTOs TCPLostRetransmit\n"
    "TcpExt: 0 17 5 40 2 1\n"
    "IpExt: InNoRoutes\n"
    "IpExt: 0\n"
)


def run_parser(tmp_path, ss_text):
    netstat = tmp_path / "netstat"
    netstat.write_text(NETSTAT)
    out = subprocess.run(
        ["awk", "-v", "ts=123", "-f", str(PARSER), str(netstat), "-"],
        input=ss_text,
        check=True,
        capture_output=True,
        text=True,
    )
    return [line.split(",") for line in out.stdout.splitlines()]


def test_parser_extracts_fields(tmp_path):
    rows = run_parser(tmp_path, SS_OUTPUT)
    header = SAMPLER_HEADER.split(",")
    assert all(len(r) == len(header) for r in rows)
    sub = dict(zip(header, rows[0]))
    assert sub["peer"] == "10.138.0.22:40002"
    assert (sub["rto_ms"], sub["rtt_ms"], sub["rttvar_ms"]) == ("228", "26.1", "3.2")
    assert (sub["retrans_cur"], sub["retrans_total"], sub["lost"], sub["backoff"]) == (
        "1",
        "37",
        "2",
        "1",
    )
    assert (sub["unacked"], sub["cwnd"], sub["ssthresh"], sub["bytes_sent"]) == (
        "4",
        "12",
        "9",
        "987654",
    )
    assert (sub["tcp_timeouts"], sub["tcp_loss_probes"], sub["tcp_fast_retrans"]) == (
        "17",
        "5",
        "40",
    )
    pub = dict(zip(header, rows[1]))
    assert (pub["peer"], pub["backoff"], pub["retrans_total"], pub["ssthresh"]) == (
        "10.138.0.22:40001",
        "0",
        "0",
        "0",
    )


def test_parser_emits_counters_without_connections(tmp_path):
    rows = run_parser(tmp_path, "")
    assert len(rows) == 1
    row = dict(zip(SAMPLER_HEADER.split(","), rows[0]))
    assert (
        row["timestamp_ns"],
        row["local"],
        row["tcp_timeouts"],
        row["tcp_lost_retransmit"],
    ) == ("123", "", "17", "1")
    assert len(rows[0]) == len(SAMPLER_HEADER.split(","))
