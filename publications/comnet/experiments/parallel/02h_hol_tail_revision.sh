#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/hol_revision_common.sh"

: "${PUB_INTERNAL_IP:?Set PUB_INTERNAL_IP in group${GROUP}.env}"
EXPERIMENT="02h_hol_tail"
OUTPUT_DIR="${RESULTS_DIR}/${EXPERIMENT}"
read -ra LOSSES <<< "${LOSSES_OVERRIDE:-5 1}"
read -ra ARMS <<< "${ARMS_OVERRIDE:-tcp:default tcp:50}"
SAMPLER_PID=""

rto_apply() {
    ssh_broker "sudo bash ${REMOTE_EXPERIMENTS_DIR}/netem/rto_min.sh apply ${PUB_INTERNAL_IP} $1"
}

rto_restore() {
    ssh_broker "sudo bash ${REMOTE_EXPERIMENTS_DIR}/netem/rto_min.sh restore ${PUB_INTERNAL_IP}"
}

start_sampler() {
    SAMPLER_PID=$(ssh_broker "nohup bash ${REMOTE_EXPERIMENTS_DIR}/monitor/tcp_info_sampler.sh 1883 0.1 \
        > /tmp/tcp_info.csv 2>/tmp/tcp_info.err & echo \$!") || SAMPLER_PID=""
}

stop_sampler() {
    local run_label="$1"
    if [ -n "$SAMPLER_PID" ]; then
        ssh_broker "kill ${SAMPLER_PID}" 2>/dev/null || true
        scp -q -i "$SSH_KEY_PATH" -o StrictHostKeyChecking=no "${SSH_USER}@${BROKER_SSH_IP}:/tmp/tcp_info.csv" \
            "${OUTPUT_DIR}/${run_label}_tcp_info.csv" 2>/dev/null || true
        warn_if_empty "${OUTPUT_DIR}/${run_label}_tcp_info.csv"
    fi
    SAMPLER_PID=""
}

collect_quic_stats() {
    local run_label="$1" index=0 remote
    for remote in $(ssh_broker "ls /tmp/quic-stats/*.csv 2>/dev/null" || true); do
        index=$((index + 1))
        scp -q -i "$SSH_KEY_PATH" -o StrictHostKeyChecking=no "${SSH_USER}@${BROKER_SSH_IP}:${remote}" \
            "${OUTPUT_DIR}/${run_label}_broker_quic_${index}.csv" || true
    done
    if [ "$index" = "0" ]; then
        echo "WARN: no broker QUIC stats for ${run_label} (broker build predates MQTT5_QUIC_STATS_DIR?)" >&2
    fi
}

tail_cleanup() {
    trap - EXIT INT TERM
    if [ -n "$SAMPLER_PID" ]; then
        ssh_broker "kill ${SAMPLER_PID}" 2>/dev/null || true
    fi
    rto_restore >/dev/null 2>&1 || true
    hol_cleanup
}

tail_run() {
    local run_label="$1" tname="$2" rto="$3" loss="$4"
    echo "[${EXPERIMENT}] ${run_label}"
    stop_broker
    clear_netem
    if [ "$rto" != "default" ]; then
        rto_apply "$rto"
    fi
    if [[ "$tname" == quic-* ]]; then
        export COLLECT_QUIC_STATS=1
    else
        export COLLECT_QUIC_STATS=0
    fi
    if start_broker "$(hol_broker_flags "$tname")"; then
        BROKER_FRESH=0
        apply_netem "$HOL_DELAY" "$loss"
        if [ "$tname" = "tcp" ]; then
            start_sampler
        fi
        hol_run_once "$OUTPUT_DIR" "$run_label" "$(hol_bench_args "$tname" 256 0)"
        stop_sampler "$run_label"
        if [ "$COLLECT_QUIC_STATS" = "1" ]; then
            collect_quic_stats "$run_label"
        fi
        clear_netem
    else
        echo "WARN: broker start failed, skipping ${run_label}" >&2
    fi
    if [ "$rto" != "default" ]; then
        rto_restore
    fi
    sleep 5
}

trap tail_cleanup EXIT
trap 'tail_cleanup; exit 130' INT
trap 'tail_cleanup; exit 143' TERM

mkdir -p "$OUTPUT_DIR"
hol_deploy_scripts
hol_record_provenance "$OUTPUT_DIR"
rto_restore

for run in $(seq 1 "$RUNS_PER_DATAPOINT"); do
    for loss in "${LOSSES[@]}"; do
        order=("${ARMS[@]}")
        if [ $((run % 2)) = 0 ]; then
            order=()
            for ((i = ${#ARMS[@]} - 1; i >= 0; i--)); do
                order+=("${ARMS[$i]}")
            done
        fi
        for arm in "${order[@]}"; do
            tname="${arm%%:*}"
            rto="${arm#*:}"
            run_label="${tname}_rto${rto}_loss${loss}pct_run${run}"
            if hol_run_complete "$OUTPUT_DIR" "$run_label"; then
                echo "  skip (complete): ${run_label}"
                continue
            fi
            tail_run "$run_label" "$tname" "$rto" "$loss"
        done
    done
done

echo "experiment ${EXPERIMENT} complete (group ${GROUP})"
