# QUIC Transport Guide

MQTT over QUIC provides modern, high-performance transport with built-in encryption, multistream support, and connection migration.

## Overview

QUIC transport offers several advantages over TCP+TLS for MQTT:

- **Built-in TLS 1.3** — encryption is mandatory in QUIC, eliminating the separate TLS handshake
- **Multistream support** — parallel MQTT operations without head-of-line blocking
- **Connection migration** — seamless network address changes for mobile clients
- **Flow headers** — stream state recovery for persistent QoS sessions
- **Datagram support** — unreliable delivery for QoS 0 (RFC 9221)

Both client and broker support QUIC transport. The client auto-detects QUIC from the URL scheme (`quic://` or `quics://`).

## Stream Strategies

QUIC multistream support allows different stream allocation strategies, each offering a different trade-off between simplicity, throughput, and topic isolation.

| Strategy | Description | Use Case |
|----------|-------------|----------|
| `ControlOnly` | Single bidirectional stream for all packets | Simple deployments, maximum compatibility |
| `DataPerPublish` | New unidirectional stream per QoS 1/2 publish | High-throughput publishing |
| `DataPerTopic` | One route per topic for the whole connection: the first 100 topics each get their own stream, or the control stream when the broker's stream limit is reached; later topics share those 100 routes | Topic isolation |

> **Note:** `DataPerSubscription` is deprecated and architecturally identical to `DataPerTopic`. Use `DataPerTopic` instead.

**Control stream** carries: CONNECT, CONNACK, SUBSCRIBE, SUBACK, UNSUBSCRIBE, UNSUBACK, PINGREQ, PINGRESP, DISCONNECT, AUTH

**Data streams** carry: PUBLISH packets — client-to-broker uses unidirectional streams; broker-to-client uses bidirectional (PerTopic, PerPublish QoS 1+) or unidirectional (PerPublish QoS 0)

**Datagrams** carry: QoS 0 PUBLISH packets that fit within max datagram size (unreliable delivery)

### Client Usage

```rust
use mqtt5::MqttClient;
use mqtt5::transport::StreamStrategy;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = MqttClient::new("quic-client");

    client.set_quic_stream_strategy(StreamStrategy::DataPerTopic).await;

    client.connect("quic://broker.example.com:14567").await?;

    // Or with custom TLS certificates loaded from PEM bytes
    let ca_pem = std::fs::read("ca.crt")?;
    client.set_tls_config(None, None, Some(ca_pem)).await?;
    client.connect("quics://broker.example.com:14567").await?;

    Ok(())
}
```

### Broker Usage (CLI)

```bash
mqttv5 broker \
  --host 0.0.0.0:1883 \
  --quic-host 0.0.0.0:14567 \
  --tls-cert server.pem \
  --tls-key server-key.pem \
  --quic-delivery-strategy per-topic
```

## Connection Migration

QUIC connection migration allows a client's network address to change (e.g., WiFi to cellular) without re-establishing the MQTT session. All streams, subscriptions, and sessions survive the migration transparently.

### Client-Side

```rust
use mqtt5::MqttClient;

let client = MqttClient::new("mobile-client");
client.connect("quic://broker.example.com:14567").await?;

client.subscribe("sensors/#", |msg| {
    println!("{}: {}", msg.topic, String::from_utf8_lossy(&msg.payload));
}).await?;

// Network changes (WiFi → cellular, etc.)
// Migrate to new local address — sessions, streams, subscriptions all survive
client.migrate().await?;

// Continue publishing/subscribing as normal
client.publish("sensors/temp", b"25.5").await?;
```

`MqttClient::migrate()` calls `Endpoint::rebind()` with a freshly bound UDP socket. Non-QUIC transports return an error from `migrate()`.

### Server-Side Detection

The broker automatically detects address changes by comparing `Connection::remote_address()` after each packet. On mismatch, it updates per-IP connection tracking atomically.

## Flow Headers

Flow headers are written at the beginning of each QUIC data stream to identify flow ownership, persistence flags, and expiry. They follow the mqtt.ai Advanced Multistreams specification and enable session state recovery across stream resets.

### Flow Header Types

| Type | Byte | Description |
|------|------|-------------|
| Control Flow | 0x11 | Flow type + flow_id (always 0x00) + flags |
| Client Data Flow | 0x12 | Flow type + flow_id + expire_interval + flags |
| Server Data Flow | 0x13 | Flow type + flow_id + expire_interval + flags |
| User-Defined | 0x14 | Flow type + application_data |

### FlowFlags (8-bit bitfield)

| Bit | Field | Description |
|-----|-------|-------------|
| 0 | `clean` | Discard previous persistent flow states |
| 1 | `abort_if_no_state` | Mandate peer abort if state unavailable |
| 2-3 | `err_tolerance` | 2-bit error tolerance level (0-3) |
| 4 | `persistent_qos` | Preserve QoS delivery states |
| 5 | `persistent_topic_alias` | Maintain topic alias mappings |
| 6 | `persistent_subscriptions` | Retain subscription data (client flows only) |
| 7 | `optional_headers` | Indicates optional headers present |

### FlowId

`FlowId(u64)` with LSB ownership bit:
- LSB = 0: client-initiated flow
- LSB = 1: server-initiated flow

## Configuration

### Client Configuration

```rust
use mqtt5::transport::quic::{QuicConfig, StreamStrategy};

let config = QuicConfig::new(
    "127.0.0.1:14567".parse()?,
    "localhost",
)
.with_verify_server_cert(false)
.with_stream_strategy(StreamStrategy::DataPerTopic)
.with_datagrams(true)
.with_flow_headers(true)
.with_flow_expire_interval(600);
```

Key `QuicConfig` options:

- TLS: `client_cert`, `client_key`, `root_certs`, `use_system_roots`, `verify_server_cert`
- Streams: `stream_strategy`, `max_concurrent_streams`
- Datagrams: `enable_datagrams`, `datagram_send_buffer_size`, `datagram_receive_buffer_size`
- Flow headers: `enable_flow_headers`, `flow_expire_interval` (default 300s), `flow_flags`

### URL-Based Connection

```rust
client.connect("quic://broker.example.com:14567").await?;   // system root certs
client.connect("quics://broker.example.com:14567").await?;   // explicit cert verification
```

### Transport Parameters

| Parameter | Client | Broker |
|-----------|--------|--------|
| Max idle timeout | 120s | 60s |
| Stream receive window | 256 KiB | 256 KiB |
| Connection receive window | 1 MiB | 1 MiB until CONNECT is accepted, then 2 × stream receive window × (stream limit + 1), at least 1 MiB (50.5 MiB with the defaults) |
| Send window | 1 MiB | 1 MiB |
| Datagram send buffer | 64 KiB (configurable) | 64 KiB |
| Datagram receive buffer | 64 KiB (configurable) | 64 KiB |

## Compatibility

Compatible with MQTT-over-QUIC brokers:
- EMQX 5.0+ (native QUIC support, single stream mode only)
- Other QUIC-enabled MQTT brokers

> **Note:** EMQX only supports Single Stream mode. Our multistream implementation is ahead of EMQX — multi-stream tests timeout because EMQX ignores client-initiated data streams.

### MQTT-over-QUIC Modes

| Mode | Description | Our Status | EMQX Status |
|------|-------------|------------|-------------|
| Single Stream | All packets on one bidirectional stream | Supported | Supported |
| Simple Multistreams | Client-initiated streams per topic/publish | Supported | Not supported |
| Advanced Multistreams | Flow headers, persistence, server-initiated | Complete | Not supported |

## Error Handling

| Condition | Error |
|-----------|-------|
| Connect timeout | `MqttError::Timeout` |
| End-of-stream | `MqttError::ClientClosed` |
| Connection/write errors | `MqttError::ConnectionError(...)` |
| Stream open failures | `MqttError::ConnectionError(...)` |
| Already connected | `MqttError::AlreadyConnected` |
| Flow header parse failure | `MqttError::ProtocolError(...)` |

## References

- [Quinn documentation](https://docs.rs/quinn/0.11.9/quinn/)
- [QUIC RFC 9000](https://www.rfc-editor.org/rfc/rfc9000.html)
- [RFC 9221 - Unreliable Datagrams](https://datatracker.ietf.org/doc/html/rfc9221)
- [EMQX QUIC documentation](https://www.emqx.io/docs/en/v5.0/mqtt-over-quic/introduction.html)
- [mqtt.ai MQTT-next specification](https://mqtt.ai/mqtt-next/)

---

## Internals (for Contributors)

This section contains source-level details for developers working on the QUIC transport implementation itself. If you are using the library as a dependency, the sections above cover everything you need.

### Implementation Status

| Feature | Status |
|---------|--------|
| Client QUIC transport (QuicTransport, QuicConfig) | Complete |
| Control stream support | Complete |
| URL parsing (quic://) | Complete |
| Certificate verification | Complete |
| Simple Multistreams (ControlOnly, DataPerPublish, DataPerTopic) | Complete |
| Per-topic stream routes (fixed for the connection, 100 routes) | Complete |
| Broker QUIC support (QuicAcceptor, multi-stream handling) | Complete |
| Server-initiated streams (ServerStreamManager) | Complete |
| Datagram support (QoS 0 over unreliable QUIC datagrams, RFC 9221) | Complete |
| Flow headers (encode/decode for types 0x11-0x14, FlowRegistry) | Complete |
| Connection migration (server detection, per-IP tracking) | Complete |
| Connection migration (client MqttClient::migrate() with Endpoint::rebind()) | Complete |

### Key Files

**Client:**
- `crates/mqtt5/src/transport/quic.rs` — QuicTransport, QuicConfig, StreamStrategy, ClientTransportConfig
- `crates/mqtt5/src/transport/quic_stream_manager.rs` — QuicStreamManager with per-topic routes and flow header support
- `crates/mqtt5/src/client/direct/mod.rs` — DirectClientInner stores quic_connection, quic_endpoint, quic_stream_manager
- `crates/mqtt5/src/client/direct/unified.rs` — UnifiedReader/UnifiedWriter with Quic variants

**Broker:**
- `crates/mqtt5/src/broker/quic_acceptor.rs` — QuicAcceptorConfig, connection/stream acceptance
- `crates/mqtt5/src/broker/server_stream_manager.rs` — ServerStreamManager for broker-to-client QUIC stream delivery
- `crates/mqtt5/src/broker/config/transport.rs` — ServerDeliveryStrategy, broker QuicConfig

**Flow Headers & State:**
- `crates/mqtt5/src/transport/flow.rs` — RFC 9000 varint, FlowId, FlowFlags, flow header types, FlowIdGenerator
- `crates/mqtt5/src/session/quic_flow.rs` — FlowState, FlowLifecycle, FlowType, FlowRegistry

### Architecture

#### Client Transport Architecture

```mermaid
graph TD
    MC[MqttClient] --> TT["TransportType::Quic(Box&lt;QuicTransport&gt;)"]
    TT --> split["QuicTransport::into_split()"]
    split --> returns["Returns 6-tuple:<br/>SendStream, RecvStream, Connection,<br/>Endpoint, StreamStrategy, datagrams_enabled"]
    returns --> DCI["DirectClientInner"]

    DCI --> writer["writer: Arc&lt;Mutex&lt;UnifiedWriter::Quic&gt;&gt;<br/>(control stream)"]
    DCI --> conn["quic_connection: Option&lt;Arc&lt;Connection&gt;&gt;"]
    DCI --> ep["quic_endpoint: Option&lt;Endpoint&gt;"]
    DCI --> sm["quic_stream_manager: Option&lt;Arc&lt;QuicStreamManager&gt;&gt;<br/>(data streams)"]
    DCI --> ss["stream_strategy: Option&lt;StreamStrategy&gt;"]
    DCI --> dg["quic_datagrams_enabled: bool"]
```

#### Multi-Stream Architecture

```mermaid
graph TD
    subgraph "QuicStreamManager (client-side, unidirectional streams)"
        C1["ControlOnly<br/>all packets on control bidirectional stream"]
        C2["DataPerPublish<br/>open_uni() per publish, finish() after send"]
        C3["DataPerTopic<br/>fixed route per topic (100 routes, shared past 100 topics):<br/>own unidirectional stream, or the control stream at the peer stream limit"]
    end

    subgraph "ServerStreamManager (broker-side)"
        S1["ControlOnly<br/>all delivery on control bidirectional stream"]
        S2["PerTopic<br/>cached bidirectional streams per topic (LRU, max 100)"]
        S3["PerPublish<br/>QoS 0: unidirectional / QoS 1+: bidirectional"]
    end
```

#### Broker Connection Handling

The broker spawns three concurrent tasks per QUIC connection: a **client handler** that processes packets from the control stream, a **datagram reader** that decodes unreliable datagrams and forwards them via mpsc channel, and a **data stream acceptor** that accepts unidirectional streams and spawns per-stream readers with flow header parsing.

Data stream readers detect flow headers by inspecting the first byte (0x11-0x13). A reader sends a client data flow header to the client handler and waits for its answer before it reads the stream's packets, and reports the end of the stream on the same channel as the packets.

The control stream, client data streams and the return direction of streams the broker opens share one budget per connection, equal to `max_packet_size`. A reader that sees a fixed header announcing more than 4096 bytes reserves that size from the budget before it reads the rest, and waits while the budget is taken. The reservation is held until the client handler has processed the packet, including while it waits in the handler's input queue. A waiting reader stops reading its stream, so QUIC flow control slows the client down instead of the broker buffering more. Packets of 4096 bytes or less are not reserved, so pings and acks are never held behind a large packet. The data a waiting stream has received but not read still counts against the connection receive window, up to one stream receive window per stream. The connection receive window is 1 MiB until the broker accepts CONNECT, because stream readers do not read before then and a client that never connects must not hold more unread data than that. Once CONNECT is accepted and the CONNACK is sent, the broker raises the window to 2 × stream receive window × (stream limit + 1), counting the client streams and the control stream, so even when every other stream waits for the budget, half of the connection window stays open to the streams that hold it and they can finish their packets. A rejected CONNECT leaves the window at 1 MiB.

### Internal Types

#### StreamStrategy (Client)

```rust
pub enum StreamStrategy {
    ControlOnly,
    DataPerPublish,
    DataPerTopic,
    #[deprecated(note = "architecturally identical to DataPerTopic; use DataPerTopic instead")]
    DataPerSubscription,
}
```

#### ServerDeliveryStrategy (Broker)

```rust
pub enum ServerDeliveryStrategy {
    ControlOnly,
    #[default]
    PerTopic,
    PerPublish,
}
```

#### ClientTransportConfig

```rust
pub struct ClientTransportConfig {
    pub insecure_tls: bool,
    pub stream_strategy: StreamStrategy,
    pub flow_headers: bool,
    pub flow_expire: Duration,
    pub max_streams: Option<usize>,
    pub datagrams: bool,
    pub connect_timeout: Duration,
}
```

#### QuicTransport

Implements the `Transport` trait. `into_split()` returns a 6-tuple: `(SendStream, RecvStream, Connection, Endpoint, StreamStrategy, bool)`. The `Endpoint` is returned so `DirectClientInner` can call `endpoint.wait_idle()` on disconnect.

Disconnect sequence:
1. `QuicStreamManager::close_all_streams()` finishes all data streams
2. `connection.close(0, b"disconnect")` sends CONNECTION_CLOSE
3. `tokio::spawn(timeout(2s, endpoint.wait_idle()))` waits for draining to complete

#### QuicStreamManager (Client)

Manages client-side data streams using `Arc<Connection>`:
- **DataPerPublish**: opens unidirectional stream, writes optional flow header + packet, calls `finish()`, then `yield_now()` to allow I/O driver to transmit
- **DataPerTopic**: keeps one route per topic for the whole connection, at most 100 routes, never evicted or closed when idle; when the broker's stream limit blocks a new stream, the route is the control stream (see Stream Lifecycle)
- **Flow headers**: when enabled, writes `DataFlowHeader` (type 0x12) at beginning of each new data stream
- **Topic aliases**: with DataPerPublish, DataPerTopic or datagrams enabled, the client sends every PUBLISH with its full topic name and no Topic Alias, and routes it by that topic. The broker keeps one alias table per connection (MQTT-3.3.2-7) and QUIC orders data only within a stream, so an alias set on one stream or datagram could be used on another before it arrived

#### QuicAcceptorConfig (Broker)

Broker-side QUIC configuration: `cert_chain`, `private_key`, optional `client_ca_certs` with `require_client_cert` for mutual TLS, `alpn_protocols` (default: `["mqtt"]`).

#### ServerStreamManager (Broker)

Manages broker-to-client QUIC stream delivery:
- **ControlOnly**: returns error (caller writes to control stream directly)
- **PerTopic**: cached bidirectional streams per topic with LRU eviction, writes server data flow header (type 0x13)
- **PerPublish**: QoS 0 uses unidirectional; QoS 1+ uses bidirectional with flow header
- **Flow-bound subscriptions**: a message for a subscription made on a client data flow goes on a cached bidirectional stream per client flow, whatever the strategy, with a server data flow header carrying a server-owned flow ID (MQoQ §9.4)

#### FlowRegistry (Client)

Client session flow state: stores up to 256 `FlowState` entries keyed by `FlowId`, tracking lifecycle, subscriptions, topic aliases, and pending packet IDs.

#### Broker Flow State

The broker keeps client flow state with the session, not the connection, so it outlives a closed connection and a session takeover (MQoQ §9.13). The client handler answers every client data flow from the flow's `clean` and `abort_if_no_state` flags (MQoQ §9.8, §9.15):

| `clean` | `abort_if_no_state` | Flow state | Answer |
|---|---|---|---|
| 1 | 1 | any | stream stopped with ERROR_DISCARD_STATE (0xBF), state discarded |
| 1 | 0 | any | served as a new flow; the previous state and its subscriptions are discarded |
| 0 | any | kept or open | recovered, with its subscriptions |
| 0 | 1 | none | stream stopped with ERROR_NO_FLOW_STATE (0xB3); a second attempt on the same connection closes it with ERROR_TOO_MANY_RECOVER_ATTEMPTS (0xB3) |
| 0 | 0 | none | served as a new flow |

A flow ended with FIN loses its state. A flow aborted by a reset, a read error, a stream ending inside a packet or the connection closing keeps it for the flow's expire interval, also while the client is disconnected, and with an expire interval of 0 loses it at once. A session that ends (clean start, session expiry, or a session expiry interval of 0 at disconnect) ends its flows. A session holds up to 256 flows; a new flow past that is refused with ERROR_FLOW_REFUSED (0xBE). Flow state is not persisted, so when the broker restores sessions at startup it drops their flow-bound subscriptions. `specs/tla/flow-recovery` has the model this follows.

### Variable-Length Integers

Flow headers use RFC 9000 encoding (2-bit length prefix), distinct from MQTT's variable-length integer format:

| Range | Bytes | Prefix |
|-------|-------|--------|
| 0-63 | 1 | 0b00 |
| 64-16383 | 2 | 0b01 |
| 16384-1073741823 | 4 | 0b10 |
| 1073741824-4611686018427387903 | 8 | 0b11 |

### Stream Lifecycle

- **DataPerPublish (client):** open_uni → write flow header → write packet → finish() → yield_now()
- **DataPerTopic (client):** a topic keeps one route for the whole connection. The first 100 topics each get a route of their own: a unidirectional stream, or the control stream (see Peer stream limit). Every later topic uses one of those 100 routes, picked by a hash of the topic, and shares it with the topics already on it. Routes are not evicted and not closed when idle; they end with the connection. A route is replaced only when its stream has failed (the broker stopped or reset it, or a write failed), or when `discard_flow` discards its flow. A stopped stream is noticed by the next write to it, which fails; the write after that opens the new route. The broker reads each stream in its own task, and the client cannot tell when the broker has read the end of a stream it finished, so a topic moved to another route could have its next packets overtake earlier ones (#475). A SUBSCRIBE with one filter goes on that filter's own route when the filter has one or one of the 100 is still free, and on the control stream otherwise; an UNSUBSCRIBE with one filter goes on the filter's own route, and on the control stream when the filter has none, so it reaches the broker on the flow the subscription was made on (the broker matches an UNSUBSCRIBE by flow). A subscription made on a topic flow lasts until it is unsubscribed: MQoQ §9.13 removes a flow's subscriptions when its stream ends with FIN, and the route's stream is not finished while the client is connected (#476). Topics past the first 100 share a route, so a large packet on one of them holds up the others on that route.
- **DataPerTopic (broker):** Cached with 300s idle timeout and LRU eviction at 100 entries. Streams are finished on eviction.
- **Peer stream limit (client):** a new route is a stream only if the broker's concurrent stream limit allows one right away; otherwise it is the control stream, and it stays the control stream for the connection. Since topic streams stay open, the client holds at most 100 topic streams, or fewer when the broker's limit is lower. A SUBSCRIBE that goes on a control-stream route is an ordinary subscription. No stream is finished to win stream credit. The standalone `QuicStreamManager::send_on_topic_stream` and `send_packet_on_stream`, which have no control stream, still wait for stream credit.
- **Control stream:** Persists for connection lifetime. Only closed on disconnect.

### Disconnect Draining

On client disconnect, `conn.close()` is called followed by a background `timeout(2s, endpoint.wait_idle())`. This adapts to actual RTT: completes fast at low latency, waits longer at high latency.

### Dependencies

The project uses Quinn 0.11.x. Both client and broker set ALPN to `mqtt`.

### Testing

**Against our broker (`quic_integration.rs`):**
- test_quic_basic_connection, test_quic_basic_pubsub
- test_quic_qos0_fire_and_forget, test_quic_qos1_at_least_once, test_quic_qos2_exactly_once
- test_quic_control_only_strategy, test_quic_data_per_publish_strategy, test_quic_data_per_topic_strategy
- test_quic_concurrent_publishes, test_quic_large_message, test_quic_reconnect

**Connection migration (`quic_migration_tests.rs`):**
- test_quic_migration_detected_by_server, test_quic_migration_qos1_survives
- test_quic_multiple_migrations, test_migrate_non_quic_returns_error, test_migrate_not_connected_returns_error
