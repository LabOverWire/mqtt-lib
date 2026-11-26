#!/usr/bin/env bash
set -euo pipefail

: "${GROUP:?Set GROUP=1|2|3}"
PART="${PART:-hol}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

run_tput_part() {
    local attempt
    for attempt in 1 2 3 4 5; do
        if PHASE=qos1 bash "${HERE}/03e_single_segment.sh"; then
            return 0
        fi
        echo "phase qos1 attempt ${attempt} failed; resuming in 120 s" >&2
        sleep 120
    done
    return 1
}

case "$PART" in
    hol) ;;
    tput) run_tput_part; exit ;;
    *) echo "unknown PART ${PART} (hol|tput)" >&2; exit 1 ;;
esac

: "${HOL_QOS1_BENCH:?Set HOL_QOS1_BENCH to a bench binary on the pub VM whose HOL mode subscribes at --qos; mqttv5 0.28.6 through 0.29.10 subscribe HOL topics at QoS 0, so --qos 1 would cover only the publish leg}"
HOL_BENCH="$HOL_QOS1_BENCH"
source "${HERE}/hol_revision_common.sh"

EXPERIMENT="02f_hol_qos1"
read -ra LOSSES <<< "${LOSSES_OVERRIDE:-0 1 2 5}"
read -ra TRANSPORTS <<< "$(hol_transports)"
INFLIGHT="${QOS1_INFLIGHT:-32}"

trap hol_cleanup EXIT
trap 'hol_cleanup; exit 130' INT
trap 'hol_cleanup; exit 143' TERM

hol_deploy_scripts
hol_record_provenance "${RESULTS_DIR}/${EXPERIMENT}"

for tname in "${TRANSPORTS[@]}"; do
    for loss in "${LOSSES[@]}"; do
        hol_cell "$EXPERIMENT" "${tname}_qos1_loss${loss}pct" "$(hol_broker_flags "$tname")" "$loss" \
            "$(hol_bench_args "$tname" 256 1) --inflight ${INFLIGHT}"
    done
done

echo "experiment ${EXPERIMENT} complete (group ${GROUP})"
