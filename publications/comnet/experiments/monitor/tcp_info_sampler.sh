#!/usr/bin/env bash
set -euo pipefail

PORT="${1:?usage: $0 <local_port> [interval_s]}"
INTERVAL="${2:-0.1}"
PARSER="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/tcp_info_parse.awk"

echo "timestamp_ns,local,peer,rto_ms,rtt_ms,rttvar_ms,cwnd,ssthresh,unacked,retrans_cur,retrans_total,lost,backoff,bytes_sent,bytes_retrans,segs_out,data_segs_out,delivered,tcp_timeouts,tcp_loss_probes,tcp_fast_retrans,tcp_spurious_rtos,tcp_lost_retransmit"
while true; do
    ts=$(date +%s%N)
    ss -tinH state established "( sport = :${PORT} )" | awk -v ts="$ts" -f "$PARSER" /proc/net/netstat -
    sleep "$INTERVAL"
done
