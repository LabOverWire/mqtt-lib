#!/usr/bin/env bash
set -euo pipefail

ACTION="${1:?usage: $0 apply <dst_ip> <rto_min_ms> | restore <dst_ip> | show <dst_ip>}"
DST="${2:?usage: $0 apply <dst_ip> <rto_min_ms> | restore <dst_ip> | show <dst_ip>}"
STATE="${RTO_STATE_DIR:-/tmp}/rto_min_${DST}.saved"

show() {
    echo "route ${DST}/32: $(ip route show exact "${DST}/32")"
}

case "$ACTION" in
    apply)
        RTO_MIN_MS="${3:?usage: $0 apply <dst_ip> <rto_min_ms>}"
        if [ ! -e "$STATE" ]; then
            ip route show exact "${DST}/32" > "$STATE"
        fi
        read -r -a hop <<< "$(ip route get "$DST" | head -1)"
        via=""
        dev=""
        for i in "${!hop[@]}"; do
            case "${hop[$i]}" in
                via) via="${hop[$((i + 1))]}" ;;
                dev) dev="${hop[$((i + 1))]}" ;;
            esac
        done
        ip route replace "${DST}/32" ${via:+via "$via"} dev "$dev" rto_min lock "${RTO_MIN_MS}ms"
        ip route flush cache
        show
        ;;
    restore)
        if [ -e "$STATE" ]; then
            saved=$(cat "$STATE")
            if [ -n "$saved" ]; then
                read -r -a route <<< "$saved"
                ip route replace "${route[@]}"
            else
                ip route del "${DST}/32" 2>/dev/null || true
            fi
            rm -f "$STATE"
        fi
        ip route flush cache
        show
        ;;
    show)
        show
        ;;
    *)
        echo "unknown action ${ACTION}" >&2
        exit 1
        ;;
esac
