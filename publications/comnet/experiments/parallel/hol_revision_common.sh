#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common_parallel.sh"

RESULTS_DIR="${RESULTS_OVERRIDE:-${ROOT_DIR}/results-revision}"
python3 -I "${SCRIPT_DIR}/results_guard.py" "$RESULTS_DIR" "${ROOT_DIR}/results-v5"
mkdir -p "$RESULTS_DIR"
RUNS_PER_DATAPOINT="${RUNS_OVERRIDE:-15}"
HOL_DELAY=25
HOL_BENCH="${HOL_BENCH:-mqttv5}"
HOL_TRACE_DIR="/tmp/hol-traces"

HOL_CA="--ca-cert /opt/mqtt-certs/ca.pem"
HOL_BROKER_BASE="--tls-cert /opt/mqtt-certs/server.pem --tls-key /opt/mqtt-certs/server.key --quic-host 0.0.0.0:14567"

declare -A HOL_CLIENT_ARGS=(
    [tcp]="--url mqtt://${BROKER_IP}:1883"
    [quic-control]="--url quic://${BROKER_IP}:14567 ${HOL_CA} --quic-stream-strategy control-only"
    [quic-pertopic]="--url quic://${BROKER_IP}:14567 ${HOL_CA} --quic-stream-strategy per-topic"
    [quic-perpub]="--url quic://${BROKER_IP}:14567 ${HOL_CA} --quic-stream-strategy per-publish"
)
declare -A HOL_BROKER_DELIVERY=(
    [tcp]=""
    [quic-control]="--quic-delivery-strategy control-only"
    [quic-pertopic]="--quic-delivery-strategy per-topic"
    [quic-perpub]="--quic-delivery-strategy per-publish"
)

hol_transports() {
    echo "${TRANSPORTS_OVERRIDE:-tcp quic-control quic-pertopic quic-perpub}"
}

hol_broker_flags() {
    echo "${HOL_BROKER_BASE} ${HOL_BROKER_DELIVERY[$1]}"
}

hol_bench_args() {
    local tname="$1" payload="$2" qos="$3"
    echo "${HOL_CLIENT_ARGS[$tname]} --mode hol-blocking --topics 8 --duration 60 --warmup 5 --payload-size ${payload} --rate 500 --qos ${qos} --trace-dir ${HOL_TRACE_DIR}"
}

hol_deploy_scripts() {
    local host
    for host in ssh_broker ssh_pub; do
        COPYFILE_DISABLE=1 tar --no-xattrs -C "$ROOT_DIR" -czf - netem monitor | \
            "$host" "sudo mkdir -p ${REMOTE_EXPERIMENTS_DIR} && sudo chown \$(id -u):\$(id -g) ${REMOTE_EXPERIMENTS_DIR} && tar -xzmf - -C ${REMOTE_EXPERIMENTS_DIR}"
    done
}

hol_record_provenance() {
    local output_dir="$1"
    mkdir -p "$output_dir"
    {
        echo "=== $(date -u +%FT%TZ) $0 group ${GROUP}"
        echo "local git: $(git -C "$ROOT_DIR" log -1 --format=%H)"
        echo "env: RUNS_PER_DATAPOINT=${RUNS_PER_DATAPOINT} HOL_BENCH=${HOL_BENCH}"
        ssh_broker "uname -r; mqttv5 --version; sha256sum \$(readlink -f \$(command -v mqttv5)); ip route show; sysctl net.ipv4.tcp_congestion_control net.ipv4.tcp_early_retrans net.ipv4.tcp_recovery" || true
        ssh_pub "uname -r; ${HOL_BENCH} --version; sha256sum \$(readlink -f \$(command -v ${HOL_BENCH}))" || true
    } >> "${output_dir}/run_info.txt" 2>&1
}

hol_start_monitors() {
    BROKER_MONITOR_PID=$(ssh_broker "nohup bash ${REMOTE_EXPERIMENTS_DIR}/monitor/resource_monitor.sh ${BROKER_PID} \
        > /tmp/monitor.csv 2>&1 & echo \$!") || BROKER_MONITOR_PID=""
    PUB_MONITOR_PID=$(ssh_pub "nohup bash ${REMOTE_EXPERIMENTS_DIR}/monitor/client_monitor.sh \
        > /tmp/client_monitor.csv 2>&1 & echo \$!") || PUB_MONITOR_PID=""
}

hol_stop_monitors() {
    local output_dir="$1" run_label="$2"
    if [ -n "$BROKER_MONITOR_PID" ]; then
        ssh_broker "kill ${BROKER_MONITOR_PID}" 2>/dev/null || true
    fi
    if [ -n "$PUB_MONITOR_PID" ]; then
        ssh_pub "kill ${PUB_MONITOR_PID}" 2>/dev/null || true
    fi
    scp -q -i "$SSH_KEY_PATH" -o StrictHostKeyChecking=no "${SSH_USER}@${BROKER_SSH_IP}:/tmp/monitor.csv" \
        "${output_dir}/${run_label}_broker_resources.csv" 2>/dev/null || true
    scp -q -i "$SSH_KEY_PATH" -o StrictHostKeyChecking=no "${SSH_USER}@${PUB_IP}:/tmp/client_monitor.csv" \
        "${output_dir}/${run_label}_pub_resources.csv" 2>/dev/null || true
    BROKER_MONITOR_PID=""
    PUB_MONITOR_PID=""
}

hol_run_once() {
    local output_dir="$1" run_label="$2" bench_args="$3"
    echo "  running (co-located): ${run_label}"
    hol_start_monitors
    ssh_pub "rm -rf ${HOL_TRACE_DIR}; ulimit -n 65536; ${HOL_BENCH} bench ${bench_args}" \
        > "${output_dir}/${run_label}.json" 2>/dev/null || true
    hol_stop_monitors "$output_dir" "$run_label"
    local csv
    for csv in messages.csv quinn_stats.csv; do
        scp -q -i "$SSH_KEY_PATH" -o StrictHostKeyChecking=no "${SSH_USER}@${PUB_IP}:${HOL_TRACE_DIR}/${csv}" \
            "${output_dir}/${run_label}_${csv}" 2>/dev/null || true
    done
    warn_if_empty "${output_dir}/${run_label}.json"
}

hol_run_complete() {
    [ -s "$1/$2.json" ]
}

hol_cell_complete() {
    local output_dir="$1" label="$2" run
    for run in $(seq 1 "$RUNS_PER_DATAPOINT"); do
        hol_run_complete "$output_dir" "${label}_run${run}" || return 1
    done
}

hol_cell() {
    local experiment="$1" label="$2" broker_flags="$3" loss="$4" bench_args="$5"
    local output_dir="${RESULTS_DIR}/${experiment}"
    mkdir -p "$output_dir"
    if hol_cell_complete "$output_dir" "$label"; then
        echo "  skip (already complete): ${label}"
        return 0
    fi
    echo "[${experiment}] ${label}"
    stop_broker
    if ! start_broker "$broker_flags"; then
        echo "WARN: broker start failed, skipping ${label}" >&2
        return 0
    fi
    apply_netem "$HOL_DELAY" "$loss"
    local run run_label
    for run in $(seq 1 "$RUNS_PER_DATAPOINT"); do
        run_label="${label}_run${run}"
        if hol_run_complete "$output_dir" "$run_label"; then
            echo "  skip (complete): ${run_label}"
            continue
        fi
        if [ "$BROKER_FRESH" = "1" ]; then
            BROKER_FRESH=0
        elif ! restart_broker; then
            echo "WARN: broker restart failed, skipping ${run_label}" >&2
            continue
        fi
        hol_run_once "$output_dir" "$run_label" "$bench_args"
        sleep 5
    done
    clear_netem
}

hol_cleanup() {
    trap - EXIT INT TERM
    stop_broker || true
    clear_netem >/dev/null 2>&1 || true
}
