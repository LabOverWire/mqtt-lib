#!/bin/bash
set -e

echo "Building WASM package..."
cd "$(dirname "$0")/.."

CARGO_PROFILE_RELEASE_OPT_LEVEL=z cargo build --target wasm32-unknown-unknown --release --features client,broker,codec

target_dir="${CARGO_TARGET_DIR:-../../target}"
mkdir -p examples/pkg
wasm-bindgen --target web --out-dir examples/pkg "$target_dir/wasm32-unknown-unknown/release/mqtt5_wasm.wasm"

VERSION=$(grep '^version' Cargo.toml | head -1 | sed 's/.*"\(.*\)".*/\1/')
cat > examples/pkg/package.json << EOF
{
  "name": "mqtt5-wasm",
  "type": "module",
  "version": "$VERSION",
  "description": "MQTT v5.0 WebAssembly client and broker for browser environments",
  "license": "MIT OR Apache-2.0",
  "main": "mqtt5_wasm.js",
  "types": "mqtt5_wasm.d.ts"
}
EOF

echo "Copying to example directories..."
cp -r examples/pkg examples/websocket/
cp -r examples/pkg examples/local-broker/
cp -r examples/pkg examples/broker-bridge/
cp -r examples/pkg examples/will-message/
cp -r examples/pkg examples/shared-subscription/
cp -r examples/pkg examples/auth-tools/
cp -r examples/pkg examples/google-jwt-auth/
cp -r examples/pkg examples/rapid-ports/
cp -r examples/pkg examples/request-response/
cp -r examples/pkg examples/retained-messages/
cp -r examples/pkg examples/topic-aliases/
cp -r examples/pkg examples/session-recovery/
cp -r examples/pkg examples/sys-monitoring/
cp -r examples/pkg examples/message-expiry/
cp -r examples/pkg examples/flow-control/
cp -r examples/pkg examples/broadcast-channel/
cp -r examples/pkg examples/subscription-ids/
cp -r examples/pkg examples/acl-permissions/
cp -r examples/pkg examples/codec-compression/
cp -r examples/pkg examples/loop-prevention/
cp -r examples/pkg examples/change-only-delivery/
cp -r examples/pkg examples/qos2-recovery/
cp -r examples/pkg examples/connectivity-detection/
cp -r examples/pkg examples/load-balancer-redirect/

echo "✨ Build complete!"
echo ""
echo "Available examples:"
echo ""
echo "WebSocket (external broker):"
echo "  cd examples/websocket"
echo "  python3 -m http.server 8000"
echo ""
echo "Local broker (in-tab):"
echo "  cd examples/local-broker"
echo "  python3 -m http.server 8000"
echo ""
echo "Broker Bridge (two brokers):"
echo "  cd examples/broker-bridge"
echo "  python3 -m http.server 8000"
echo ""
echo "Will Message (Last Will and Testament):"
echo "  cd examples/will-message"
echo "  python3 -m http.server 8000"
echo ""
echo "Shared Subscription (Load Balancing):"
echo "  cd examples/shared-subscription"
echo "  python3 -m http.server 8000"
echo ""
echo "Auth Tools (Password & ACL Generator):"
echo "  cd examples/auth-tools"
echo "  python3 -m http.server 8000"
echo ""
echo "Google JWT Auth (Federated Authentication):"
echo "  cd examples/google-jwt-auth"
echo "  ./run.sh"
echo ""
echo "Rapid Ports (Quick Port Testing):"
echo "  cd examples/rapid-ports"
echo "  python3 -m http.server 8000"
echo ""
echo "Request/Response (RPC Pattern):"
echo "  cd examples/request-response"
echo "  python3 -m http.server 8000"
echo ""
echo "Retained Messages (Persistent State):"
echo "  cd examples/retained-messages"
echo "  python3 -m http.server 8000"
echo ""
echo "Topic Aliases (Bandwidth Optimization):"
echo "  cd examples/topic-aliases"
echo "  python3 -m http.server 8000"
echo ""
echo "Session Recovery (Reconnection Demo):"
echo "  cd examples/session-recovery"
echo "  python3 -m http.server 8000"
echo ""
echo "\$SYS Monitoring (Broker Dashboard):"
echo "  cd examples/sys-monitoring"
echo "  python3 -m http.server 8000"
echo ""
echo "Message Expiry (TTL Demo):"
echo "  cd examples/message-expiry"
echo "  python3 -m http.server 8000"
echo ""
echo "Flow Control (Backpressure Demo):"
echo "  cd examples/flow-control"
echo "  python3 -m http.server 8000"
echo ""
echo "BroadcastChannel (Cross-Tab Demo):"
echo "  cd examples/broadcast-channel"
echo "  python3 -m http.server 8000"
echo ""
echo "Subscription IDs (Message Routing):"
echo "  cd examples/subscription-ids"
echo "  python3 -m http.server 8000"
echo ""
echo "ACL Permissions (Permission Denial Demo):"
echo "  cd examples/acl-permissions"
echo "  python3 -m http.server 8000"
echo ""
echo "Codec Compression (Gzip/Deflate Demo):"
echo "  cd examples/codec-compression"
echo "  python3 -m http.server 8000"
echo ""
echo "Loop Prevention (Duplicate Blocking Demo):"
echo "  cd examples/loop-prevention"
echo "  python3 -m http.server 8000"
echo ""
echo "QoS 2 Recovery (Mid-Flight Recovery):"
echo "  cd examples/qos2-recovery"
echo "  python3 -m http.server 8000"
echo ""
echo "Connectivity Detection (Online/Offline):"
echo "  cd examples/connectivity-detection"
echo "  python3 -m http.server 8000"
echo ""
echo "Load Balancer Redirect (Server Redirect):"
echo "  cd examples/load-balancer-redirect"
echo "  python3 -m http.server 8000"
echo ""
echo "Then open http://localhost:8000 in your browser"
