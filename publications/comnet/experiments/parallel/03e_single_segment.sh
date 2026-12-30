#!/usr/bin/env bash
set -euo pipefail
if [ "${BASH_VERSINFO[0]}" -lt 4 ]; then
    echo "bash 4 or newer is required for associative arrays (found ${BASH_VERSION}); on macOS put a Homebrew bash first in PATH" >&2
    exit 1
fi
DRY_RUN="${DRY_RUN:-0}"
if [ "$DRY_RUN" = "1" ]; then
    GCP_PROJECT="${GCP_PROJECT:-dry-run}"
    GCP_ACCOUNT="${GCP_ACCOUNT:-dry-run}"
fi
source "$(dirname "${BASH_SOURCE[0]}")/common_parallel.sh"

: "${PHASE:?Set PHASE=calib|calib-direct|accuracy|routercheck|main|crosscheck|hol|capped|paced|cleanrate|bcfleet|bclater|qos1|payload|holref|holsweep|holrto|holemqx|holpayload|holpackets|payloadpackets|sweeppackets|holjitter|emqxpackets|holgrid|tput|tputmethod|tputwindow|limits|connlat}"
: "${ROUTER_IP:?Set ROUTER_IP in group${GROUP}.env}"
: "${ROUTER_HOP_US:?Set ROUTER_HOP_US (measured router one-way delay, microseconds) in group${GROUP}.env}"
: "${PUB_INTERNAL_IP:?Set PUB_INTERNAL_IP in group${GROUP}.env}"
: "${SUB_INTERNAL_IP:?Set SUB_INTERNAL_IP in group${GROUP}.env}"
ROUTER_GUARD="${ROUTER_GUARD:-0}"
if [ "$ROUTER_HOP_US" -lt 0 ] || [ "$ROUTER_HOP_US" -ge 10000 ]; then
    echo "ROUTER_HOP_US=${ROUTER_HOP_US} is outside [0, 10000)" >&2
    exit 1
fi

RESULTS_DIR="${ROOT_DIR}/results-v5"
PLAN_RUNS=""
param_phase() {
    case "$1" in
        holref|holsweep|holrto|holemqx|holpayload|holpackets|payloadpackets|sweeppackets|holjitter|emqxpackets|holgrid|tput|tputmethod|tputwindow|limits|connlat) return 0 ;;
        *) return 1 ;;
    esac
}
capture_phase() {
    case "$1" in
        holpackets|payloadpackets|sweeppackets|holjitter|emqxpackets|holgrid) return 0 ;;
        *) return 1 ;;
    esac
}
emqx_phase() {
    case "$1" in
        holemqx|emqxpackets) return 0 ;;
        *) return 1 ;;
    esac
}
revision_phase() {
    case "$1" in
        qos1|payload|cleanrate) return 0 ;;
        capped|paced) [ "${REVISION:-0}" = "1" ] ;;
        *) param_phase "$1" ;;
    esac
}
if revision_phase "$PHASE"; then
    if [ "$DRY_RUN" = "1" ]; then
        REVISION_BUILD_SHA="${REVISION_BUILD_SHA:-dry-run}"
    fi
    : "${REVISION_BUILD_SHA:?Set REVISION_BUILD_SHA to the sha256 of the revision mqttv5 build installed on broker, pub and sub}"
    RESULTS_DIR="${RESULTS_OVERRIDE:-${ROOT_DIR}/results-revision}"
    PLAN_RUNS="${RUNS_OVERRIDE:-$(python3 "${SCRIPT_DIR}/03e_plan.py" --group "$GROUP" --phase "$PHASE" --default-runs)}"
fi
case "$PHASE" in
    qos1) EXPERIMENT="03i_qos1_g${GROUP}" ;;
    payload) EXPERIMENT="03j_payload_g${GROUP}" ;;
    capped) EXPERIMENT="03f_capped_g${GROUP}" ;;
    paced) EXPERIMENT="03g_paced_g${GROUP}" ;;
    cleanrate) EXPERIMENT="03n_cleanrate_g${GROUP}" ;;
    bcfleet|bclater) EXPERIMENT="03h_buildcheck_g${GROUP}" ;;
    holref) EXPERIMENT="02j_holref_g${GROUP}" ;;
    holsweep) EXPERIMENT="02k_holsweep_g${GROUP}" ;;
    holrto) EXPERIMENT="02l_holrto_g${GROUP}" ;;
    holemqx) EXPERIMENT="02m_holemqx_g${GROUP}" ;;
    holpayload) EXPERIMENT="02n_holpayload_g${GROUP}" ;;
    holpackets) EXPERIMENT="02o_holpackets_g${GROUP}" ;;
    payloadpackets) EXPERIMENT="02p_payloadpackets_g${GROUP}" ;;
    sweeppackets) EXPERIMENT="02q_sweeppackets_g${GROUP}" ;;
    holjitter) EXPERIMENT="02r_holjitter_g${GROUP}" ;;
    emqxpackets) EXPERIMENT="02s_emqxpackets_g${GROUP}" ;;
    holgrid) EXPERIMENT="02t_holgrid_g${GROUP}" ;;
    tput) EXPERIMENT="03k_tput_g${GROUP}" ;;
    tputmethod) EXPERIMENT="03l_tputmethod_g${GROUP}" ;;
    tputwindow) EXPERIMENT="03m_tputwindow_g${GROUP}" ;;
    limits) EXPERIMENT="04c_limits_g${GROUP}" ;;
    connlat) EXPERIMENT="01b_connlat_g${GROUP}" ;;
    *) EXPERIMENT="03e_single_segment_g${GROUP}" ;;
esac
if revision_phase "$PHASE"; then
    python3 -I "${SCRIPT_DIR}/results_guard.py" "$RESULTS_DIR" "${ROOT_DIR}/results-v5"
fi
OUTPUT_DIR="${RESULTS_DIR}/${EXPERIMENT}"
PLAN="${OUTPUT_DIR}/plan_${PHASE}${BLOCK:+_b${BLOCK}}${PLAN_RUNS:+_n${PLAN_RUNS}}.csv"
MANIFEST="${OUTPUT_DIR}/manifest.csv"
REMOTE_DIR="$REMOTE_EXPERIMENTS_DIR"
CONFIG_DIR="$OUTPUT_DIR"
if [ "$DRY_RUN" = "1" ]; then
    CONFIG_DIR=$(mktemp -d "${TMPDIR:-/tmp}/03e_dry_${PHASE}_g${GROUP}.XXXXXX")
    if [ ! -f "$PLAN" ]; then
        PLAN="${CONFIG_DIR}/$(basename "$PLAN")"
    fi
else
    mkdir -p "$OUTPUT_DIR"
fi

if [ "$PHASE" = "calib-direct" ]; then
    EXPECTED_PATH="off"
    HOP_US=0
else
    EXPECTED_PATH="on"
    HOP_US="$ROUTER_HOP_US"
fi

CA="--ca-cert /opt/mqtt-certs/ca.pem"
BROKER_FIXED="--allow-anonymous --host 0.0.0.0:1883 --storage-backend memory --max-clients 50000"
BROKER_TLS="--tls-cert /opt/mqtt-certs/server.pem --tls-key /opt/mqtt-certs/server.key"
BROKER_BASE="${BROKER_TLS} --quic-host 0.0.0.0:14567"
TPUT_ARGS="--mode throughput --duration 60 --warmup 5 --payload-size 256 --qos 0 --publishers 16 --subscribers 8 --inflight 64"
TPUT1C_ARGS="--mode throughput --duration 60 --warmup 5 --payload-size 256 --publishers 1 --topics 8 --subscribers 1 --inflight 64"
CONN_ARGS="--mode connections --concurrency 1 --duration 30"
PAYLOAD_BYTES_PER_SEC=$((500 * 256))
HOL_TOPICS=8
HOL_ARGS="--mode hol-blocking --topics ${HOL_TOPICS} --duration 60 --warmup 5 --payload-size 256 --rate 500 --trace-dir /tmp/hol-traces"
HOL_QOS1_INFLIGHT=32
HOL_BENCH="mqttv5"
if [ "$PHASE" = "holjitter" ]; then
    HOL_BENCH="mqttv5-publish-jitter"
    if [ "$DRY_RUN" = "1" ]; then
        JITTER_CLIENT_SHA="${JITTER_CLIENT_SHA:-dry-run}"
    fi
    : "${JITTER_CLIENT_SHA:?Set JITTER_CLIENT_SHA to the sha256 of the mqttv5-publish-jitter build installed on pub}"
fi
QUIC_URL="--url quic://${BROKER_IP}:14567 ${CA}"

declare -A CLIENT_ARGS=(
    [tcp]="--url mqtt://${BROKER_IP}:1883"
    [tls]="--url mqtts://${BROKER_IP}:8883 ${CA}"
    [quic-main]="${QUIC_URL} --quic-stream-strategy control-only"
    [quic-main-ppub]="${QUIC_URL} --quic-stream-strategy per-publish"
    [quic-main-ptopic]="${QUIC_URL} --quic-stream-strategy per-topic"
    [quic-ctl]="${QUIC_URL} --quic-stream-strategy control-only"
    [quic-ptopic]="${QUIC_URL} --quic-stream-strategy per-topic"
    [quic-ppub]="${QUIC_URL} --quic-stream-strategy per-publish"
    [tcp-q1]="--url mqtt://${BROKER_IP}:1883"
    [tls-q1]="--url mqtts://${BROKER_IP}:8883 ${CA}"
    [quic-main-q1]="${QUIC_URL} --quic-stream-strategy control-only"
    [emqx-control]="${QUIC_URL} --quic-stream-strategy control-only"
    [emqx-substreams]="${QUIC_URL} --quic-stream-strategy control-only --hol-subscription-streams"
    [emqx-substreams-wildcard]="${QUIC_URL} --quic-stream-strategy control-only --hol-subscription-streams --hol-wildcard"
    [mqtt5-control]="${QUIC_URL} --quic-stream-strategy control-only"
    [mqtt5-pertopic]="${QUIC_URL} --quic-stream-strategy control-only"
    [mqtt5-pertopic-wildcard]="${QUIC_URL} --quic-stream-strategy control-only --hol-wildcard"
    [conn-tcp]="--url mqtt://${BROKER_IP}:1883 ${CA}"
    [conn-tls]="--url mqtts://${BROKER_IP}:8883 ${CA}"
    [conn-quic]="${QUIC_URL}"
)
declare -A BROKER_EXTRA=(
    [tcp]=""
    [tls]=""
    [quic-main]=""
    [quic-main-ppub]=""
    [quic-main-ptopic]=""
    [quic-ctl]="--quic-delivery-strategy control-only"
    [quic-ptopic]="--quic-delivery-strategy per-topic"
    [quic-ppub]="--quic-delivery-strategy per-publish"
    [tcp-q1]=""
    [tls-q1]=""
    [quic-main-q1]=""
    [emqx-control]=""
    [emqx-substreams]=""
    [emqx-substreams-wildcard]=""
    [mqtt5-control]="--quic-delivery-strategy control-only"
    [mqtt5-pertopic]="--quic-delivery-strategy per-topic"
    [mqtt5-pertopic-wildcard]="--quic-delivery-strategy per-topic"
    [conn-tcp]=""
    [conn-tls]=""
    [conn-quic]=""
)
declare -A BROKER_LISTENERS=(
    [conn-tcp]=""
    [conn-tls]="$BROKER_TLS"
)
declare -A BASE_DELAY_US=([tput]=10000 [hol]=25000 [tput1c]=25000 [conn]=0)
declare -A PARAM=()
declare -A DRY_CELLS=()
DRY_ROWS=0
DRY_SECONDS=0
RERUN_SHA="7c65659d5e768d8a38f251bfbdb96c0ee9bdcaa79e2fd5eda36ac4f644377a07"
FOLLOWUP_SHA="f7f2afe469b3328b0b4929dfc14031c47d889b655c9c04f9956bc86912f734d7"
rated_phase() {
    case "$1" in
        capped|paced|cleanrate|bcfleet|bclater) return 0 ;;
        *) return 1 ;;
    esac
}
if revision_phase "$PHASE"; then
    EXPECTED_SHA="$REVISION_BUILD_SHA"
elif [ "$PHASE" = "bcfleet" ] || ! rated_phase "$PHASE"; then
    EXPECTED_SHA="$RERUN_SHA"
else
    EXPECTED_SHA="$FOLLOWUP_SHA"
fi
if param_phase "$PHASE"; then
    MANIFEST_HEADER="label,order,phase,mode,config,loss,run,workload,router_probe,broker_probe,rate,payload,params,delay_us,router_hop_us,router_guard,path_state,ilb_health,ilb_health_after,started,finished,binary_sha,broker_kind,quic_stats,tcp_info,broker_config_sha,broker_flags,bench_args"
elif rated_phase "$PHASE"; then
    MANIFEST_HEADER="label,order,phase,mode,config,loss,run,workload,router_probe,broker_probe,rate,delay_us,router_hop_us,router_guard,path_state,ilb_health,ilb_health_after,started,finished,binary_sha,broker_flags,bench_args"
else
    MANIFEST_HEADER="label,order,phase,mode,config,loss,run,workload,router_probe,broker_probe,delay_us,router_hop_us,router_guard,path_state,ilb_health,ilb_health_after,started,finished,broker_flags,bench_args"
fi
SKIPPED=0

scp_router() {
    scp -q -i "$SSH_KEY_PATH" -o StrictHostKeyChecking=no -o ProxyJump="${SSH_USER}@${BROKER_SSH_IP}" \
        "${SSH_USER}@${ROUTER_IP}:$1" "$2"
}

scp_broker() {
    scp -q -i "$SSH_KEY_PATH" -o StrictHostKeyChecking=no "${SSH_USER}@${BROKER_SSH_IP}:$1" "$2"
}

deploy_scripts() {
    local host
    for host in ssh_broker ssh_pub ssh_sub ssh_router; do
        COPYFILE_DISABLE=1 tar --no-xattrs -C "$ROOT_DIR" -czf - netem monitor | \
            "$host" "sudo mkdir -p ${REMOTE_DIR} && sudo chown \$(id -u):\$(id -g) ${REMOTE_DIR} && tar -xzmf - -C ${REMOTE_DIR}"
    done
}

stop_leftover_probes() {
    ssh_broker "sudo pkill -INT -x bpftrace; for _ in \$(seq 1 20); do pgrep -x bpftrace >/dev/null || break; sleep 0.5; done; ! pgrep -x bpftrace" || return 1
    ssh_router "sudo pkill -INT -x bpftrace; for _ in \$(seq 1 20); do pgrep -x bpftrace >/dev/null || break; sleep 0.5; done; ! pgrep -x bpftrace" || return 1
}

reset_impairment() {
    ssh_broker "sudo bash ${REMOTE_DIR}/netem/clear.sh" >/dev/null || return 1
    ssh_router "sudo bash ${REMOTE_DIR}/netem/router_loss.sh 0" >/dev/null || return 1
}

ilb_healthy() {
    local state
    state=$(ilb_health)
    echo "$state"
    [ "$state" = "HEALTHY" ]
}

preflight_step() {
    local report="$1" name="$2"
    shift 2
    echo "=== ${name} ===" >> "$report"
    if ! "$@" >> "$report" 2>&1; then
        echo "PREFLIGHT FAILED at '${name}', see ${report}" >&2
        tail -n 20 "$report" >&2
        exit 1
    fi
}

host_report() {
    "$1" "uname -r; sha256sum ${REMOTE_DIR}/netem/* ${REMOTE_DIR}/monitor/*; ethtool -k ens4; mqttv5 --version; sha256sum \$(readlink -f \$(command -v mqttv5))"
}

binary_check() {
    local host sha
    for host in ssh_broker ssh_pub ssh_sub; do
        sha=$("$host" "sha256sum \$(readlink -f \$(command -v mqttv5)) | cut -d' ' -f1" < /dev/null) || return 1
        echo "${host} ${sha}"
        if [ "$sha" != "$EXPECTED_SHA" ]; then
            echo "binary mismatch on ${host}: ${sha} (expected ${EXPECTED_SHA})" >&2
            return 1
        fi
    done
}

jitter_client_check() {
    local sha
    sha=$(ssh_pub "sha256sum \$(command -v ${HOL_BENCH}) | cut -d' ' -f1" < /dev/null) || return 1
    echo "${HOL_BENCH} ${sha}"
    [ "$sha" = "$JITTER_CLIENT_SHA" ]
}

parse_params() {
    PARAM=()
    local pair pairs
    IFS=';' read -ra pairs <<< "$1"
    for pair in "${pairs[@]}"; do
        case "${pair%%=*}" in
            qos|topics|holrate|rto|streams|window|delay|inflight|jitter)
                PARAM[${pair%%=*}]="${pair#*=}"
                ;;
            *)
                echo "unknown plan parameter '${pair}'" >&2
                return 1
                ;;
        esac
    done
}

emqx_ctl() {
    ssh_broker "sudo runuser -u emqx -- env HOME=/var/lib/emqx /usr/bin/emqx ctl $*"
}

stop_emqx() {
    ssh_broker "sudo systemctl stop emqx" 2>/dev/null || true
}

start_emqx() {
    local attempt waited
    for attempt in 1 2 3; do
        echo "starting emqx on ${BROKER_IP} (group ${GROUP}) [attempt ${attempt}]..."
        ssh_broker "sudo systemctl start emqx" || true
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

emqx_installed() {
    ssh_broker "dpkg-query -W -f='\${Package} \${Version}' emqx-enterprise"
}

bench_has_subscription_streams() {
    ssh_pub "mqttv5 bench --help" | grep -- '--hol-subscription-streams'
}

check_stream_mapping() {
    local config="$1" trace="$2" pairs streams
    [ -s "$trace" ] || return 0
    pairs=$(awk -F, 'NR > 1 { print $1 "," $6 }' "$trace" | sort -u | wc -l | tr -d ' ')
    streams=$(awk -F, 'NR > 1 && $6 != 0 { print $6 }' "$trace" | sort -u | wc -l | tr -d ' ')
    case "$config" in
        emqx-control|mqtt5-control)
            if [ "$streams" != "0" ] || [ "$pairs" != "$HOL_TOPICS" ]; then
                echo "WARN: ${trace}: expected all topics on the control stream, found ${streams} data streams" >&2
            fi
            ;;
        emqx-substreams|mqtt5-pertopic|mqtt5-pertopic-wildcard)
            if [ "$streams" != "$HOL_TOPICS" ] || [ "$pairs" != "$HOL_TOPICS" ]; then
                echo "WARN: ${trace}: expected one data stream per topic, found ${streams} streams over ${pairs} topic/stream pairs" >&2
            fi
            ;;
        emqx-substreams-wildcard)
            if [ "$streams" != "1" ] || [ "$pairs" != "$HOL_TOPICS" ]; then
                echo "WARN: ${trace}: expected every topic on one wildcard data stream, found ${streams} streams over ${pairs} topic/stream pairs" >&2
            fi
            ;;
    esac
}

RTO_ACTIVE=0

rto_apply() {
    RTO_ACTIVE=1
    ssh_broker "sudo bash ${REMOTE_DIR}/netem/rto_min.sh apply ${PUB_INTERNAL_IP} $1"
}

rto_restore() {
    ssh_broker "sudo bash ${REMOTE_DIR}/netem/rto_min.sh restore ${PUB_INTERNAL_IP}"
    RTO_ACTIVE=0
}

SAMPLER_PID=""

start_sampler() {
    SAMPLER_PID=$(ssh_broker "nohup bash ${REMOTE_DIR}/monitor/tcp_info_sampler.sh 1883 0.1 \
        > /tmp/tcp_info.csv 2>/tmp/tcp_info.err & echo \$!") || SAMPLER_PID=""
}

stop_sampler() {
    local label="$1"
    if [ -n "$SAMPLER_PID" ]; then
        ssh_broker "kill ${SAMPLER_PID}" 2>/dev/null || true
        if [ -n "$label" ]; then
            scp_broker /tmp/tcp_info.csv "${OUTPUT_DIR}/${label}_tcp_info.csv" 2>/dev/null || true
            warn_if_empty "${OUTPUT_DIR}/${label}_tcp_info.csv"
        fi
    fi
    SAMPLER_PID=""
}

collect_quic_stats() {
    local label="$1" index=0 remote
    for remote in $(ssh_broker "ls /tmp/quic-stats/*.csv 2>/dev/null" || true); do
        index=$((index + 1))
        scp_broker "$remote" "${OUTPUT_DIR}/${label}_broker_quic_${index}.csv" || true
    done
    if [ "$index" = "0" ]; then
        echo "WARN: no broker QUIC stats for ${label}" >&2
    fi
}

manifest_check() {
    if [ -f "$MANIFEST" ] && [ "$(head -1 "$MANIFEST")" != "$MANIFEST_HEADER" ]; then
        echo "manifest header mismatch in ${MANIFEST}" >&2
        return 1
    fi
}

preflight() {
    local report path
    report="${OUTPUT_DIR}/preflight_${PHASE}_$(date +%Y%m%dT%H%M%S).txt"
    preflight_step "$report" "local git" git -C "$ROOT_DIR" log -1 --format=%H
    preflight_step "$report" "local changes" git -C "$ROOT_DIR" status --short -- netem monitor parallel analysis
    preflight_step "$report" "manifest header" manifest_check
    preflight_step "$report" "binary" binary_check
    if [ "$PHASE" = "holjitter" ]; then
        preflight_step "$report" "jitter client" jitter_client_check
    fi
    preflight_step "$report" "leftover probes" stop_leftover_probes
    preflight_step "$report" "broker" host_report ssh_broker
    preflight_step "$report" "pub" host_report ssh_pub
    preflight_step "$report" "sub" host_report ssh_sub
    preflight_step "$report" "router" ssh_router "uname -r; sha256sum ${REMOTE_DIR}/netem/* ${REMOTE_DIR}/monitor/*; ethtool -k ens4; command -v bpftrace; cat /sys/class/net/ens4/device/features"
    preflight_step "$report" "router setup" ssh_router "sudo bash ${REMOTE_DIR}/netem/router_setup.sh ${BROKER_IP} ${PUB_INTERNAL_IP} ${SUB_INTERNAL_IP} ${ROUTER_GUARD}"
    preflight_step "$report" "impairment reset" reset_impairment
    if [ "$PHASE" = "holrto" ]; then
        preflight_step "$report" "rto_min restore" rto_restore
    fi
    if emqx_phase "$PHASE"; then
        preflight_step "$report" "emqx installed" emqx_installed
        preflight_step "$report" "bench subscription streams" bench_has_subscription_streams
        preflight_step "$report" "emqx stopped" stop_emqx
    fi
    preflight_step "$report" "ilb health" ilb_healthy
    path=$(router_path_state)
    echo "=== router path: ${path} (expected ${EXPECTED_PATH}) ===" >> "$report"
    if [ "$path" != "$EXPECTED_PATH" ]; then
        echo "PREFLIGHT FAILED: router path is ${path}, phase ${PHASE} needs ${EXPECTED_PATH} (03e_infra.sh route-on/route-off)" >&2
        exit 1
    fi
    echo "preflight ok: ${report}"
}

set_impairment() {
    local mode="$1" loss="$2" delay_us="$3"
    case "$mode" in
        single)
            ssh_broker "sudo bash ${REMOTE_DIR}/netem/broker_netem.sh ${delay_us} 0 100000"
            ssh_router "sudo bash ${REMOTE_DIR}/netem/router_loss.sh ${loss}"
            ;;
        legacy)
            ssh_broker "sudo bash ${REMOTE_DIR}/netem/broker_netem.sh ${delay_us} ${loss} 100000"
            ssh_router "sudo bash ${REMOTE_DIR}/netem/router_loss.sh 0"
            ;;
        legacy-calib)
            ssh_broker "sudo bash ${REMOTE_DIR}/netem/broker_netem.sh ${delay_us} ${loss}"
            ssh_router "sudo bash ${REMOTE_DIR}/netem/router_loss.sh 0"
            ;;
        router)
            ssh_broker "sudo bash ${REMOTE_DIR}/netem/clear.sh"
            ssh_router "sudo bash ${REMOTE_DIR}/netem/router_loss.sh ${loss} ${delay_us}"
            ;;
        tbf)
            ssh_broker "sudo bash ${REMOTE_DIR}/netem/broker_tbf.sh ${delay_us} ${loss}"
            ssh_router "sudo bash ${REMOTE_DIR}/netem/router_loss.sh 0"
            ;;
        *)
            echo "unknown mode ${mode}" >&2
            return 1
            ;;
    esac
}

snapshot() {
    local label="$1" when="$2"
    ssh_broker "echo '=== tc ==='; tc -s -d qdisc show dev ens4; echo '=== snmp ==='; cat /proc/net/snmp; \
        echo '=== netstat ==='; cat /proc/net/netstat; echo '=== dev ==='; cat /proc/net/dev" \
        > "${OUTPUT_DIR}/${label}_broker_${when}.txt" 2>&1 || true
    ssh_router "echo '=== tc ==='; tc -s -d qdisc show dev ens4; echo '=== ingress ==='; sudo bash ${REMOTE_DIR}/netem/router_ingress_count.sh; \
        echo '=== dev ==='; cat /proc/net/dev; echo '=== softnet ==='; cat /proc/net/softnet_stat; \
        echo '=== snmp ==='; cat /proc/net/snmp; echo '=== netstat ==='; cat /proc/net/netstat; echo '=== ethtool ==='; ethtool -S ens4" \
        > "${OUTPUT_DIR}/${label}_router_${when}.txt" 2>&1 || true
}

ROUTER_PROBE_PID=""
BROKER_PROBE_PID=""
ROUTER_MONITOR_PID=""
BACKLOG_PID=""

start_probe() {
    local host="$1" script="$2"
    "$host" "sudo nohup bpftrace ${REMOTE_DIR}/netem/${script} > /tmp/probe.txt 2>&1 & echo \$!"
}

stop_probe() {
    local host="$1" pid="$2"
    "$host" "sudo kill -INT ${pid}; for _ in \$(seq 1 20); do sudo kill -0 ${pid} 2>/dev/null || break; sleep 0.5; done" || true
}

start_side_monitors() {
    ssh_router "pkill -f '[r]outer_monitor.sh'" 2>/dev/null || true
    ssh_broker "pkill -f '[b]roker_backlog.sh'" 2>/dev/null || true
    ROUTER_MONITOR_PID=$(ssh_router "nohup bash ${REMOTE_DIR}/monitor/router_monitor.sh > /tmp/router_monitor.csv 2>&1 & echo \$!") || ROUTER_MONITOR_PID=""
    BACKLOG_PID=$(ssh_broker "nohup bash ${REMOTE_DIR}/netem/broker_backlog.sh > /tmp/broker_backlog.csv 2>&1 & echo \$!") || BACKLOG_PID=""
}

stop_side_monitors() {
    local label="$1"
    if [ -n "$ROUTER_MONITOR_PID" ]; then
        ssh_router "kill ${ROUTER_MONITOR_PID}" 2>/dev/null || true
    fi
    if [ -n "$BACKLOG_PID" ]; then
        ssh_broker "kill ${BACKLOG_PID}" 2>/dev/null || true
    fi
    if [ -n "$label" ]; then
        scp_router /tmp/router_monitor.csv "${OUTPUT_DIR}/${label}_router_resources.csv" || true
        scp_broker /tmp/broker_backlog.csv "${OUTPUT_DIR}/${label}_broker_backlog.csv" || true
    fi
    ROUTER_MONITOR_PID=""
    BACKLOG_PID=""
}

CAPTURE_ACTIVE=0
CAPTURE_FILTER="udp port 14567"

start_captures() {
    ssh_router "sudo pkill -INT -x tcpdump; sudo rm -f /tmp/packets.pcap; sudo nohup tcpdump -i ens4 -Q in -s 64 -w /tmp/packets.pcap ${CAPTURE_FILTER} > /dev/null 2>&1 &" || return 1
    ssh_pub "sudo pkill -INT -x tcpdump; sudo rm -f /tmp/packets.pcap; sudo nohup tcpdump -i ens4 -s 64 -w /tmp/packets.pcap ${CAPTURE_FILTER} > /dev/null 2>&1 &" || return 1
    CAPTURE_ACTIVE=1
    sleep 2
}

stop_captures() {
    local label="$1" stop="sudo pkill -INT -x tcpdump; for _ in \$(seq 1 20); do pgrep -x tcpdump >/dev/null || break; sleep 0.5; done; sudo chmod 644 /tmp/packets.pcap"
    [ "$CAPTURE_ACTIVE" = "1" ] || return 0
    ssh_router "$stop" || true
    ssh_pub "$stop" || true
    if [ -n "$label" ]; then
        scp_router /tmp/packets.pcap "${OUTPUT_DIR}/${label}_router.pcap" || echo "WARN: router capture copy failed ${label}" >&2
        scp -q -i "$SSH_KEY_PATH" "${SSH_USER}@${PUB_IP}:/tmp/packets.pcap" "${OUTPUT_DIR}/${label}_client.pcap" || echo "WARN: client capture copy failed ${label}" >&2
    fi
    CAPTURE_ACTIVE=0
}

stop_run_probes() {
    local label="$1"
    if [ -n "$ROUTER_PROBE_PID" ]; then
        stop_probe ssh_router "$ROUTER_PROBE_PID"
        [ -n "$label" ] && { scp_router /tmp/probe.txt "${OUTPUT_DIR}/${label}_router_probe.txt" || echo "WARN: router probe copy failed ${label}" >&2; }
        ROUTER_PROBE_PID=""
    fi
    if [ -n "$BROKER_PROBE_PID" ]; then
        stop_probe ssh_broker "$BROKER_PROBE_PID"
        [ -n "$label" ] && { scp_broker /tmp/probe.txt "${OUTPUT_DIR}/${label}_broker_probe.txt" || echo "WARN: broker probe copy failed ${label}" >&2; }
        BROKER_PROBE_PID=""
    fi
}

cleanup() {
    trap - EXIT INT TERM
    stop_run_probes ""
    stop_captures ""
    stop_side_monitors ""
    stop_sampler ""
    stop_stale_monitors
    stop_broker || true
    if emqx_phase "$PHASE"; then
        stop_emqx
    fi
    if [ "$RTO_ACTIVE" = "1" ]; then
        rto_restore >/dev/null 2>&1 || true
    fi
    ssh_broker "sudo bash ${REMOTE_DIR}/netem/clear.sh" >/dev/null 2>&1 || true
    ssh_router "sudo bash ${REMOTE_DIR}/netem/router_loss.sh 0" >/dev/null 2>&1 || true
}

run_hol() {
    local label="$1" bench_args="$2"
    ssh_pub "rm -rf /tmp/hol-traces; ulimit -n 65536; ${HOL_BENCH} bench ${bench_args}" \
        > "${OUTPUT_DIR}/${label}.json" 2>/dev/null || true
    warn_if_empty "${OUTPUT_DIR}/${label}.json"
    local csv
    for csv in messages.csv quinn_stats.csv; do
        scp -q -i "$SSH_KEY_PATH" "${SSH_USER}@${PUB_IP}:/tmp/hol-traces/${csv}" \
            "${OUTPUT_DIR}/${label}_${csv}" 2>/dev/null || true
    done
}

json_complete() {
    local f="${OUTPUT_DIR}/$1.json"
    [ -f "$f" ] && [ "$(wc -c < "$f")" -gt 300 ] && python3 - "$f" <<'PY'
import json
import sys
results = json.load(open(sys.argv[1])).get("results", {})
rate = results.get("throughput_avg") or results.get("measured_rate") or results.get("connections_per_sec") or 0
sys.exit(0 if rate > 0 else 1)
PY
}

run_recorded() {
    [ -f "$MANIFEST" ] && grep -q "^$1," "$MANIFEST" && json_complete "$1"
}

run_line() {
    local order="$1" phase="$2" mode="$3" config="$4" loss="$5" run="$6" workload="$7" router_probe="$8" broker_probe="$9" rate="${10:-0}" payload="${11:-}" params="${12:-}"
    parse_params "$params"
    local label="${phase}_${mode}_${config}_loss${loss}pct_run${run}"
    local tag=""
    if param_phase "$phase"; then
        tag="${params//=/}"
        label="${phase}_${mode}_${config}${tag:+_${tag//;/_}}_loss${loss}pct_run${run}"
    fi
    if [ -n "$payload" ]; then
        label="${phase}_${mode}_${config}${tag:+_${tag//;/_}}_p${payload}_loss${loss}pct_run${run}"
    fi
    if rated_phase "$phase"; then
        label="${phase}_${mode}_${config}_r${rate}_loss${loss}pct_run${run}"
    fi
    local recorded=0
    if run_recorded "$label"; then
        recorded=1
    fi
    if [ "$recorded" = "1" ] && [ "$DRY_RUN" != "1" ]; then
        echo "  skip (complete): ${label}"
        return 0
    fi
    local delay_us=$((BASE_DELAY_US[$workload] - HOP_US))
    if [ -n "${PARAM[delay]:-}" ]; then
        delay_us=$((PARAM[delay] * 1000 - HOP_US))
    fi
    if [ "$delay_us" -lt 0 ]; then
        delay_us=0
    fi
    local broker_flags="${BROKER_LISTENERS[$config]-$BROKER_BASE} ${BROKER_EXTRA[$config]}"
    local client_args="${CLIENT_ARGS[$config]}"
    if [ -n "${PARAM[streams]:-}" ]; then
        broker_flags="${broker_flags} --quic-max-streams ${PARAM[streams]}"
        client_args="${client_args} --quic-max-streams ${PARAM[streams]}"
    fi
    if [ -n "${PARAM[window]:-}" ]; then
        broker_flags="${broker_flags} --quic-stream-window ${PARAM[window]}"
    fi
    local bench_args
    case "$workload" in
        hol) bench_args="${client_args} ${HOL_ARGS}" ;;
        tput1c) bench_args="${client_args} ${TPUT1C_ARGS}" ;;
        conn) bench_args="${client_args} ${CONN_ARGS}" ;;
        *)
            if [[ "$config" == *-q1 ]]; then
                bench_args="${client_args} ${TPUT_ARGS/--qos 0/--qos 1}"
            else
                bench_args="${client_args} ${TPUT_ARGS}"
            fi
            ;;
    esac
    if [ -n "${PARAM[topics]:-}" ]; then
        bench_args="${bench_args/--topics ${HOL_TOPICS}/--topics ${PARAM[topics]}}"
    fi
    if [ -n "${PARAM[holrate]:-}" ]; then
        bench_args="${bench_args/--rate 500/--rate ${PARAM[holrate]}}"
    fi
    if [ -n "${PARAM[jitter]:-}" ]; then
        bench_args="${bench_args} --hol-publish-jitter-us ${PARAM[jitter]}"
    fi
    if [ -n "${PARAM[qos]:-}" ]; then
        if [ "$workload" != "hol" ]; then
            bench_args="${bench_args/--qos 0/--qos ${PARAM[qos]}}"
        elif [ "${PARAM[qos]}" = "0" ]; then
            bench_args="${bench_args} --qos 0"
        else
            bench_args="${bench_args} --qos ${PARAM[qos]} --inflight ${HOL_QOS1_INFLIGHT}"
        fi
    fi
    if [ "$rate" -gt 0 ]; then
        bench_args="${bench_args} --rate ${rate}"
    fi
    if [ -n "$payload" ]; then
        bench_args="${bench_args/--payload-size 256/--payload-size ${payload}}"
        if [ -z "${PARAM[holrate]:-}" ]; then
            bench_args="${bench_args/--rate 500/--rate $((PAYLOAD_BYTES_PER_SEC / payload))}"
        fi
    fi
    local broker_kind="mqtt5" quic_stats=0 tcp_info=0 rto="${PARAM[rto]:-default}"
    if [[ "$config" == emqx-* ]]; then
        broker_kind="emqx"
        broker_flags="emqx"
    fi
    if [[ "$config" == quic-* ]] && { [ "$phase" = "holref" ] || [ "$phase" = "limits" ] || capture_phase "$phase"; }; then
        quic_stats=1
    fi
    if [[ "$config" == mqtt5-* ]] && [ "$phase" = "emqxpackets" ]; then
        quic_stats=1
    fi
    if [ "$phase" = "holrto" ]; then
        tcp_info=1
    fi
    local broker_config="" broker_config_sha=""
    if [ -n "${PARAM[inflight]:-}" ]; then
        local config_flags
        read -ra config_flags <<< "${BROKER_FIXED} ${broker_flags}"
        broker_config="broker_${config}_inflight${PARAM[inflight]}.json"
        broker_config_sha=$(python3 "${SCRIPT_DIR}/broker_config.py" --max-outbound-inflight "${PARAM[inflight]}" \
            --out "${CONFIG_DIR}/${broker_config}" "${config_flags[@]}")
        broker_flags="--config /tmp/${broker_config}"
    fi
    if [ "$DRY_RUN" = "1" ]; then
        echo "DRY #${order} label=${label} recorded=${recorded} mode=${mode} loss=${loss} delay_us=${delay_us} broker_kind=${broker_kind} rto_min=${rto} quic_stats=${quic_stats} tcp_info=${tcp_info} broker=[${broker_flags}]${broker_config:+ broker_config=${CONFIG_DIR}/${broker_config} sha256=${broker_config_sha}} bench=[${bench_args}]"
        DRY_CELLS[${label%_run*}]=1
        DRY_ROWS=$((DRY_ROWS + 1))
        if [ "$workload" = "conn" ]; then
            DRY_SECONDS=$((DRY_SECONDS + 30 + 15))
        else
            DRY_SECONDS=$((DRY_SECONDS + 60 + 5 + 25))
        fi
        return 0
    fi
    echo "[${EXPERIMENT}] #${order} ${label} delay=${delay_us}us"

    rm -f "${OUTPUT_DIR}/${label}.json" "${OUTPUT_DIR}/${label}_pub.json"
    stop_broker
    if emqx_phase "$phase"; then
        stop_emqx
    fi
    reset_impairment
    local path health health_after
    path=$(router_path_state)
    health=$(ilb_health)
    if [ "$path" != "$EXPECTED_PATH" ] || [ "$health" != "HEALTHY" ]; then
        echo "WARN: router path ${path} (expected ${EXPECTED_PATH}), ilb '${health}'; skipping ${label}" >&2
        SKIPPED=$((SKIPPED + 1))
        return 0
    fi
    if [ "$rto" != "default" ]; then
        rto_apply "$rto"
    fi
    set_impairment "$mode" "$loss" "$delay_us"
    if [ -n "$broker_config" ]; then
        ssh_broker "cat > /tmp/${broker_config}" < "${CONFIG_DIR}/${broker_config}"
    fi
    COLLECT_QUIC_STATS="$quic_stats"
    local broker_started=1
    if [ "$broker_kind" = "emqx" ]; then
        start_emqx || broker_started=0
    else
        start_broker "$broker_flags" || broker_started=0
    fi
    if [ "$broker_started" = "0" ]; then
        echo "WARN: broker start failed, skipping ${label}" >&2
        if [ "$RTO_ACTIVE" = "1" ]; then
            rto_restore
        fi
        SKIPPED=$((SKIPPED + 1))
        return 0
    fi
    local started
    started=$(date +%s)

    snapshot "$label" before
    if [ "$router_probe" = "1" ]; then
        ROUTER_PROBE_PID=$(start_probe ssh_router netem_probe.bt) || { ROUTER_PROBE_PID=""; echo "WARN: router probe start failed ${label}" >&2; }
    fi
    if [ "$broker_probe" = "1" ]; then
        local broker_script="netem_probe.bt"
        [ "$mode" = "tbf" ] && broker_script="tbf_probe.bt"
        [ "$mode" = "router" ] || [ "$mode" = "single" ] || [ "$mode" = "legacy-calib" ] && broker_script="tcp_cwr_probe.bt"
        BROKER_PROBE_PID=$(start_probe ssh_broker "$broker_script") || { BROKER_PROBE_PID=""; echo "WARN: broker probe start failed ${label}" >&2; }
    fi
    if [ -n "$ROUTER_PROBE_PID$BROKER_PROBE_PID" ]; then
        sleep 3
    fi
    start_monitors
    start_side_monitors
    if [ "$tcp_info" = "1" ]; then
        start_sampler
    fi
    if capture_phase "$phase" && { [[ "$config" == quic-* ]] || [ "$phase" = "emqxpackets" ]; }; then
        start_captures || echo "WARN: packet capture start failed ${label}" >&2
    fi

    case "$workload" in
        hol) run_hol "$label" "$bench_args" ;;
        conn) run_bench_pub_only "$EXPERIMENT" "$label" "$bench_args" ;;
        *) run_bench_split "$EXPERIMENT" "$label" "$bench_args" ;;
    esac

    stop_captures "$label"
    stop_sampler "$label"
    stop_side_monitors "$label"
    stop_monitors "$OUTPUT_DIR" "$label"
    stop_run_probes "$label"
    if [ "$quic_stats" = "1" ]; then
        collect_quic_stats "$label"
    fi
    snapshot "$label" after
    health_after=$(ilb_health)
    if [ "$RTO_ACTIVE" = "1" ]; then
        rto_restore
    fi
    if emqx_phase "$phase"; then
        check_stream_mapping "$config" "${OUTPUT_DIR}/${label}_messages.csv"
    fi

    if ! json_complete "$label"; then
        echo "WARN: no usable result for ${label}; not recorded, will retry on resume" >&2
        SKIPPED=$((SKIPPED + 1))
        sleep 5
        return 0
    fi
    [ -f "$MANIFEST" ] || echo "$MANIFEST_HEADER" > "$MANIFEST"
    if param_phase "$phase"; then
        echo "${label},${order},${phase},${mode},${config},${loss},${run},${workload},${router_probe},${broker_probe},${rate},${payload},${params},${delay_us},${HOP_US},${ROUTER_GUARD},${path},\"${health}\",\"${health_after}\",${started},$(date +%s),${EXPECTED_SHA},${broker_kind},${quic_stats},${tcp_info},${broker_config_sha},\"${broker_flags}\",\"${bench_args}\"" >> "$MANIFEST"
    elif rated_phase "$phase"; then
        echo "${label},${order},${phase},${mode},${config},${loss},${run},${workload},${router_probe},${broker_probe},${rate},${delay_us},${HOP_US},${ROUTER_GUARD},${path},\"${health}\",\"${health_after}\",${started},$(date +%s),${EXPECTED_SHA},\"${broker_flags}\",\"${bench_args}\"" >> "$MANIFEST"
    else
        echo "${label},${order},${phase},${mode},${config},${loss},${run},${workload},${router_probe},${broker_probe},${delay_us},${HOP_US},${ROUTER_GUARD},${path},\"${health}\",\"${health_after}\",${started},$(date +%s),\"${broker_flags}\",\"${bench_args}\"" >> "$MANIFEST"
    fi
    sleep 5
}

if [ "$DRY_RUN" != "1" ]; then
    trap cleanup EXIT
    trap 'cleanup; exit 130' INT
    trap 'cleanup; exit 143' TERM
fi

case "${PHASE}:${DRY_RUN}" in
    main:0|crosscheck:0|hol:0)
        if ! python3 "${ROOT_DIR}/analysis/single_segment_accept.py" "$OUTPUT_DIR"; then
            if [ -z "${ACCEPT_OVERRIDE:-}" ]; then
                echo "pilot acceptance has not passed for ${EXPERIMENT}; refusing PHASE=${PHASE} (set ACCEPT_OVERRIDE=<reason> to proceed)" >&2
                exit 1
            fi
            echo "$(date -u +%FT%TZ) PHASE=${PHASE} proceeding despite failed pilot acceptance: ${ACCEPT_OVERRIDE}" | tee -a "${OUTPUT_DIR}/acceptance_overrides.log" >&2
        fi
        ;;
esac

python3 "${SCRIPT_DIR}/03e_plan.py" --group "$GROUP" --phase "$PHASE" ${BLOCK:+--block "$BLOCK"} ${PLAN_RUNS:+--runs "$PLAN_RUNS"} --out "$PLAN"
if [ "$DRY_RUN" = "1" ]; then
    echo "DRY RUN phase=${PHASE} group=${GROUP} experiment=${EXPERIMENT} results=${OUTPUT_DIR} plan=${PLAN} binary_sha=${EXPECTED_SHA}"
else
    deploy_scripts
    preflight
fi

while IFS=, read -r order phase mode config loss run workload router_probe broker_probe rate payload params; do
    [ "$order" = "order" ] && continue
    run_line "$order" "$phase" "$mode" "$config" "$loss" "$run" "$workload" "$router_probe" "$broker_probe" "${rate%$'\r'}" "${payload%$'\r'}" "${params%$'\r'}" < /dev/null
done < "$PLAN"

if [ "$DRY_RUN" = "1" ]; then
    echo "DRY SUMMARY phase=${PHASE} group=${GROUP} rows=${DRY_ROWS} cells=${#DRY_CELLS[@]} estimated_seconds=${DRY_SECONDS} estimated_hours=$(awk -v s="$DRY_SECONDS" 'BEGIN { printf "%.1f", s / 3600 }')"
    echo "DRY RUN complete: nothing was executed; generated files are in ${CONFIG_DIR}"
    exit 0
fi
if [ "$SKIPPED" -gt 0 ]; then
    echo "experiment ${EXPERIMENT} phase ${PHASE} INCOMPLETE: ${SKIPPED} runs skipped or unusable; rerun to retry them" >&2
    exit 2
fi
echo "experiment ${EXPERIMENT} phase ${PHASE} complete"
