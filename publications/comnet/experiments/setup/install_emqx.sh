#!/usr/bin/env bash
set -euo pipefail

EMQX_VERSION="${EMQX_VERSION:-5.10.5}"
EMQX_DEB_SHA256="${EMQX_DEB_SHA256:-5839e0530314dafb8c1b1a30eee0cb0200e21e8de678da2afbbf75e43db8cb96}"
EMQX_QUIC_PORT="${EMQX_QUIC_PORT:-14567}"
EMQX_PEER_BIDI_STREAM_COUNT="${EMQX_PEER_BIDI_STREAM_COUNT:-100}"
EMQX_MAX_MQUEUE_LEN="${EMQX_MAX_MQUEUE_LEN:-10000}"
CERT_DIR="${CERT_DIR:-/opt/mqtt-certs}"

emqx_ctl() {
    runuser -u emqx -- env HOME=/var/lib/emqx /usr/bin/emqx ctl "$@"
}

if [ "$(id -u)" -ne 0 ]; then
    echo "run as root (sudo bash $0)" >&2
    exit 1
fi

if ! grep -qx 'ID=ubuntu' /etc/os-release || ! grep -qx 'VERSION_ID="24.04"' /etc/os-release; then
    echo "expected Ubuntu 24.04" >&2
    exit 1
fi

DEB="emqx-enterprise-${EMQX_VERSION}-ubuntu24.04-amd64.deb"
URL="https://packages.emqx.io/emqx-ee/e${EMQX_VERSION}/${DEB}"
WORK_DIR=$(mktemp -d)
trap 'rm -rf "${WORK_DIR}"' EXIT

installed=$(dpkg-query -W -f='${Version}' emqx-enterprise 2>/dev/null || true)
if [ "${installed}" != "${EMQX_VERSION}" ]; then
    curl -fsSL -o "${WORK_DIR}/${DEB}" "${URL}"
    echo "${EMQX_DEB_SHA256}  ${WORK_DIR}/${DEB}" | sha256sum -c -
    DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "${WORK_DIR}/${DEB}"
fi

systemctl disable --now emqx >/dev/null 2>&1 || true

install -d -o emqx -g emqx -m 0750 /etc/emqx/certs/bench
install -o emqx -g emqx -m 0644 "${CERT_DIR}/server.pem" /etc/emqx/certs/bench/server.pem
install -o emqx -g emqx -m 0600 "${CERT_DIR}/server.key" /etc/emqx/certs/bench/server.key

install -d /etc/systemd/system/emqx.service.d
cat > /etc/systemd/system/emqx.service.d/bench.conf <<EOF
[Service]
Environment=EMQX_NODE__NAME=emqx@127.0.0.1
Environment=EMQX_LISTENERS__QUIC__DEFAULT__ENABLE=true
Environment=EMQX_LISTENERS__QUIC__DEFAULT__BIND=0.0.0.0:${EMQX_QUIC_PORT}
Environment=EMQX_LISTENERS__QUIC__DEFAULT__SSL_OPTIONS__CERTFILE=/etc/emqx/certs/bench/server.pem
Environment=EMQX_LISTENERS__QUIC__DEFAULT__SSL_OPTIONS__KEYFILE=/etc/emqx/certs/bench/server.key
Environment=EMQX_LISTENERS__QUIC__DEFAULT__PEER_BIDI_STREAM_COUNT=${EMQX_PEER_BIDI_STREAM_COUNT}
Environment=EMQX_MQTT__MAX_MQUEUE_LEN=${EMQX_MAX_MQUEUE_LEN}
Environment=EMQX_DURABLE_SESSIONS__ENABLE=false
EOF
systemctl daemon-reload

systemctl start emqx
for _ in $(seq 1 60); do
    if emqx_ctl status 2>/dev/null | grep -q "is started"; then
        break
    fi
    sleep 1
done
emqx_ctl status
emqx_ctl listeners | grep -A6 '^quic:default'
emqx_ctl conf show listeners | sed -n '/^  quic {/,/^  }/p' | grep -E 'peer_bidi_stream_count|certfile|keyfile|bind'
emqx_ctl conf show mqtt | grep max_mqueue_len
for lib in /usr/lib/emqx/lib/quicer-* /usr/lib/emqx/lib/emqtt-*; do
    echo "${lib##*/}"
done
systemctl stop emqx
echo "EMQX ${EMQX_VERSION} installed; QUIC on ${EMQX_QUIC_PORT}, peer_bidi_stream_count=${EMQX_PEER_BIDI_STREAM_COUNT}; service left stopped"
