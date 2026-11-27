#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/common_parallel.sh"

EXPERIMENT="02i_emqx_stream_mapping"
LOSSES=(0 1 2 5)
DELAY=25
RUNS_PER_DATAPOINT="${RUNS_OVERRIDE:-15}"
TOPICS=8
RATE=500
PAYLOAD=256
DURATION=60
WARMUP=5
QUIC_PORT=14567
TRACE_DIR="/tmp/hol-traces"

read -ra SCP_OPTS <<< "$SSH_OPTS"

RESULTS_DIR="${RESULTS_OVERRIDE:-${ROOT_DIR}/results-revision}"
python3 -I "${SCRIPT_DIR}/results_guard.py" "$RESULTS_DIR" "${ROOT_DIR}/results-v5"
OUTPUT_DIR="${RESULTS_DIR}/${EXPERIMENT}"
mkdir -p "$OUTPUT_DIR"

CA="--ca-cert /opt/mqtt-certs/ca.pem"
URL="quic://${BROKER_IP}:${QUIC_PORT}"
MQTT5_BROKER_FLAGS="--tls-cert /opt/mqtt-certs/server.pem --tls-key /opt/mqtt-certs/server.key --quic-host 0.0.0.0:${QUIC_PORT}"

declare -A ARM_BROKER
ARM_BROKER[emqx-control]="emqx"
ARM_BROKER[emqx-substreams]="emqx"
ARM_BROKER[emqx-substreams-wildcard]="emqx"
ARM_BROKER[mqtt5-control]="mqtt5"
ARM_BROKER[mqtt5-pertopic]="mqtt5"

declare -A ARM_DELIVERY
ARM_DELIVERY[emqx-control]=""
ARM_DELIVERY[emqx-substreams]=""
ARM_DELIVERY[emqx-substreams-wildcard]=""
ARM_DELIVERY[mqtt5-control]="--quic-delivery-strategy control-only"
ARM_DELIVERY[mqtt5-pertopic]="--quic-delivery-strategy per-topic"

declare -A ARM_CLIENT
ARM_CLIENT[emqx-control]="--quic-stream-strategy control-only"
ARM_CLIENT[emqx-substreams]="--quic-stream-strategy control-only --hol-subscription-streams"
ARM_CLIENT[emqx-substreams-wildcard]="--quic-stream-strategy control-only --hol-subscription-streams --hol-wildcard"
ARM_CLIENT[mqtt5-control]="--quic-stream-strategy control-only"
ARM_CLIENT[mqtt5-pertopic]="--quic-stream-strategy control-only"

: "${ARMS:=emqx-control emqx-substreams emqx-substreams-wildcard mqtt5-control mqtt5-pertopic}"
read -ra ARM_LIST <<< "$ARMS"

emqx_ctl() {
    ssh_broker "sudo runuser -u emqx -- env HOME=/var/lib/emqx /usr/bin/emqx ctl $*"
}

stop_emqx() {
    ssh_broker "sudo systemctl stop emqx" 2>/dev/null || true
}

start_emqx() {
    local attempt
    for attempt in 1 2 3; do
        echo "starting emqx on ${BROKER_IP} (group ${GROUP}) [attempt ${attempt}]..."
        ssh_broker "sudo systemctl start emqx" || true
        local waited
        for waited in $(seq 1 60); do
            if emqx_ctl status 2>/dev/null | grep -q "is started" \
                && emqx_ctl listeners 2>/dev/null | grep -A5 '^quic:default' | grep -q 'running *: true'; then
                BROKER_PID=$(ssh_broker "pgrep -o -u emqx beam.smp") || BROKER_PID=""
                echo "emqx ready after ${waited}s, beam pid: ${BROKER_PID}"
                return 0
            fi
            sleep 1
        done
        echo "WARN: emqx not ready after attempt ${attempt}" >&2
        stop_emqx
    done
    echo "ERROR: emqx failed to start on ${BROKER_IP}" >&2
    return 1
}

restart_emqx() {
    if [ -n "$CUR_NETEM_DELAY" ]; then
        ssh_broker "sudo bash /opt/mqtt-lib/experiments/netem/clear.sh" 2>/dev/null || true
    fi
    stop_emqx
    if ! start_emqx; then
        restore_netem || true
        return 1
    fi
    restore_netem
}

start_arm_broker() {
    local arm="$1"
    case "${ARM_BROKER[$arm]}" in
        emqx)
            stop_broker
            start_emqx
            ;;
        mqtt5)
            stop_emqx
            start_broker "${MQTT5_BROKER_FLAGS} ${ARM_DELIVERY[$arm]}"
            ;;
    esac
}

restart_arm_broker() {
    local arm="$1"
    case "${ARM_BROKER[$arm]}" in
        emqx) restart_emqx ;;
        mqtt5) restart_broker ;;
    esac
}

stop_all_brokers() {
    stop_broker
    stop_emqx
}

start_monitors() {
    BROKER_MONITOR_PID=$(ssh_broker "nohup bash ${REMOTE_EXPERIMENTS_DIR}/monitor/resource_monitor.sh ${BROKER_PID} \
        > /tmp/monitor.csv 2>&1 & echo \$!") || BROKER_MONITOR_PID=""
    PUB_MONITOR_PID=$(ssh_pub "nohup bash ${REMOTE_EXPERIMENTS_DIR}/monitor/client_monitor.sh \
        > /tmp/client_monitor.csv 2>&1 & echo \$!") || PUB_MONITOR_PID=""
}

stop_monitors() {
    local run_label="$1"
    ssh_broker "kill ${BROKER_MONITOR_PID}" 2>/dev/null || true
    ssh_pub "kill ${PUB_MONITOR_PID}" 2>/dev/null || true
    scp -i "$SSH_KEY_PATH" "${SCP_OPTS[@]}" "${SSH_USER}@${BROKER_SSH_IP}:/tmp/monitor.csv" \
        "${OUTPUT_DIR}/${run_label}_broker_resources.csv" 2>/dev/null || true
    scp -i "$SSH_KEY_PATH" "${SCP_OPTS[@]}" "${SSH_USER}@${PUB_IP}:/tmp/client_monitor.csv" \
        "${OUTPUT_DIR}/${run_label}_pub_resources.csv" 2>/dev/null || true
    BROKER_MONITOR_PID=""
    PUB_MONITOR_PID=""
}

collect_traces() {
    local run_label="$1"
    local csv
    for csv in messages.csv quinn_stats.csv; do
        scp -i "$SSH_KEY_PATH" "${SCP_OPTS[@]}" "${SSH_USER}@${PUB_IP}:${TRACE_DIR}/${csv}" \
            "${OUTPUT_DIR}/${run_label}_${csv}" 2>/dev/null || true
    done
    ssh_pub "rm -rf ${TRACE_DIR}" 2>/dev/null || true
}

check_stream_mapping() {
    local arm="$1"
    local trace="$2"
    [ -s "$trace" ] || return 0
    local streams
    streams=$(awk -F, 'NR > 1 { print $1 "," $6 }' "$trace" | sort -u | wc -l | tr -d ' ')
    local distinct
    distinct=$(awk -F, 'NR > 1 && $6 != 0 { print $6 }' "$trace" | sort -u | wc -l | tr -d ' ')
    case "$arm" in
        emqx-control|mqtt5-control)
            if [ "$distinct" != "0" ] || [ "$streams" != "$TOPICS" ]; then
                echo "WARN: ${trace}: expected all topics on the control stream, found ${distinct} data streams" >&2
            fi
            ;;
        emqx-substreams|mqtt5-pertopic)
            if [ "$distinct" != "$TOPICS" ] || [ "$streams" != "$TOPICS" ]; then
                echo "WARN: ${trace}: expected one data stream per topic, found ${distinct} streams over ${streams} topic/stream pairs" >&2
            fi
            ;;
        emqx-substreams-wildcard)
            if [ "$distinct" != "1" ] || [ "$streams" != "$TOPICS" ]; then
                echo "WARN: ${trace}: expected every topic on one wildcard data stream, found ${distinct} streams over ${streams} topic/stream pairs" >&2
            fi
            ;;
    esac
}

record_versions() {
    {
        echo "experiment=${EXPERIMENT} group=${GROUP} date=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo "pub_mqttv5=$(ssh_pub "mqttv5 --version" 2>/dev/null || echo unknown)"
        echo "broker_mqttv5=$(ssh_broker "mqttv5 --version" 2>/dev/null || echo unknown)"
        echo "emqx=$(ssh_broker "dpkg-query -W -f='\${Package} \${Version}' emqx-enterprise" 2>/dev/null || echo unknown)"
        echo "kernel=$(ssh_broker "uname -r" 2>/dev/null || echo unknown)"
    } > "${OUTPUT_DIR}/versions_group${GROUP}.txt"
}

preflight() {
    if ! ssh_pub "mqttv5 bench --help" | grep -q -- '--hol-subscription-streams'; then
        echo "ERROR: mqttv5 on ${PUB_IP} lacks --hol-subscription-streams; deploy the revision build" >&2
        exit 1
    fi
    if ! ssh_broker "dpkg-query -W -f='\${Version}' emqx-enterprise" >/dev/null 2>&1; then
        echo "ERROR: EMQX not installed on ${BROKER_IP}; run setup/install_emqx.sh there" >&2
        exit 1
    fi
}

preflight
record_versions
stop_all_brokers

for arm in "${ARM_LIST[@]}"; do
    if [ -z "${ARM_BROKER[$arm]+set}" ]; then
        echo "WARN: unknown arm ${arm}, skipping" >&2
        continue
    fi
    if ! start_arm_broker "$arm"; then
        echo "WARN: broker start failed for ${arm}, skipping arm" >&2
        continue
    fi
    arm_fresh=1

    for loss in "${LOSSES[@]}"; do
        apply_netem "$DELAY" "$loss"
        label="${arm}_loss${loss}pct"
        echo "[${EXPERIMENT}] ${label}"

        bench_args="--url ${URL} ${CA} ${ARM_CLIENT[$arm]} --mode hol-blocking --topics ${TOPICS} --duration ${DURATION} --warmup ${WARMUP} --payload-size ${PAYLOAD} --rate ${RATE} --trace-dir ${TRACE_DIR}"

        for run in $(seq 1 "$RUNS_PER_DATAPOINT"); do
            run_label="${label}_run${run}"
            if [ -s "${OUTPUT_DIR}/${run_label}.json" ]; then
                echo "  exists: ${run_label}"
                continue
            fi
            if [ "$arm_fresh" = "1" ]; then
                arm_fresh=0
            elif ! restart_arm_broker "$arm"; then
                echo "WARN: broker restart failed, skipping ${run_label}" >&2
                continue
            fi
            start_monitors
            echo "  running: ${run_label}"
            ssh_pub "ulimit -n 65536; mqttv5 bench ${bench_args}" \
                > "${OUTPUT_DIR}/${run_label}.json" 2> "${OUTPUT_DIR}/${run_label}.log" || true
            warn_if_empty "${OUTPUT_DIR}/${run_label}.json"
            stop_monitors "$run_label"
            collect_traces "$run_label"
            check_stream_mapping "$arm" "${OUTPUT_DIR}/${run_label}_messages.csv"
            sleep 5
        done

        clear_netem
    done
done

stop_all_brokers
echo "experiment ${EXPERIMENT} complete (group ${GROUP})"
