#!/usr/bin/env bash
set -u

GROUP="${1:?usage: $0 <group> <phase>[:runs] ...}"
shift
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
LOG_DIR="${SCRIPT_DIR}/../results-revision/campaign-logs"
MAX_ATTEMPTS="${MAX_ATTEMPTS:-8}"
: "${REVISION_BUILD_SHA:?Set REVISION_BUILD_SHA}"
: "${GCP_PROJECT:?Set GCP_PROJECT}"
: "${GCP_ACCOUNT:?Set GCP_ACCOUNT}"
export REVISION=1
mkdir -p "$LOG_DIR"
cd "$SCRIPT_DIR" || exit 1

failed=0
for entry in "$@"; do
    phase="${entry%%:*}"
    runs=""
    [ "$entry" != "$phase" ] && runs="${entry#*:}"
    attempt=1
    while :; do
        log="${LOG_DIR}/g${GROUP}_${phase}_attempt${attempt}.log"
        echo "$(date -u +%FT%TZ) group ${GROUP} phase ${phase} attempt ${attempt} start"
        if [ -n "$runs" ]; then
            GROUP="$GROUP" PHASE="$phase" RUNS_OVERRIDE="$runs" bash 03e_single_segment.sh > "$log" 2>&1
        else
            GROUP="$GROUP" PHASE="$phase" bash 03e_single_segment.sh > "$log" 2>&1
        fi
        status=$?
        if [ "$status" -eq 0 ] && grep -q "phase ${phase} complete" "$log"; then
            echo "$(date -u +%FT%TZ) group ${GROUP} phase ${phase} complete after ${attempt} attempt(s)"
            break
        fi
        echo "$(date -u +%FT%TZ) group ${GROUP} phase ${phase} attempt ${attempt} not complete (status ${status})"
        if [ "$attempt" -ge "$MAX_ATTEMPTS" ]; then
            echo "$(date -u +%FT%TZ) group ${GROUP} phase ${phase} GAVE UP after ${attempt} attempts"
            failed=1
            break
        fi
        attempt=$((attempt + 1))
        sleep 60
    done
done
echo "$(date -u +%FT%TZ) group ${GROUP} campaign finished failed=${failed}"
exit "$failed"
