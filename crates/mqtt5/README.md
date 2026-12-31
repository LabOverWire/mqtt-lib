# mqtt5

Full-featured MQTT v5.0 and v3.1.1 client and broker for native platforms (Linux, macOS, Windows). This is the primary crate for building MQTT applications — it provides both the async client for connecting to any MQTT broker and a production-ready broker implementation with multi-transport support, authentication, and bridging. For browser environments, see the companion `mqtt5-wasm` crate.

## Features

- MQTT v5.0 and v3.1.1 protocol support
- Multiple transports: TCP, TLS, WebSocket, QUIC
- QUIC multistream support with flow headers
- QUIC connection migration for mobile clients
- Automatic reconnection with exponential backoff
- Configurable keepalive with timeout tolerance
- Mock client for unit testing
- OpenTelemetry distributed tracing (optional feature)
- Broker gated behind the `broker` feature (on by default) for lean client-only builds

## Installation

```toml
[dependencies]
mqtt5 = "0.56"
```

### Client-only builds

The broker is enabled by default via the `broker` feature. If you only need the client, disable default features to drop the broker and its dependencies (`argon2`, `regex`, `toml`, `hyper`, ...):

```toml
[dependencies]
mqtt5 = { version = "0.56", default-features = false }
```

## Quick Start

### Client

```rust
use mqtt5::{MqttClient, ConnectOptions};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = MqttClient::new("client-id");
    let options = ConnectOptions::new("client-id".to_string());

    client.connect_with_options("mqtt://localhost:1883", options).await?;
    client.publish("topic", b"message").await?;
    client.disconnect().await?;

    Ok(())
}
```

### Broker

```rust
use mqtt5::broker::{MqttBroker, BrokerConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut broker = MqttBroker::bind("0.0.0.0:1883").await?;
    broker.run().await?;
    Ok(())
}
```

## Broker

The broker handles the full MQTT v5.0 and v3.1.1 protocol with cross-version interoperability. It supports **QoS 0, 1, and 2** with proper flow control, **session persistence** (clean start, session expiry, message queuing), **retained messages**, **shared subscriptions** for load balancing across clients, and **will messages** (Last Will and Testament).

### Transport & Security

Four transport types can run simultaneously in a single broker instance. **TCP** serves standard MQTT on port 1883. **TLS/SSL** provides encrypted MQTT on port 8883 with certificate authentication and client certificate validation. **WebSocket** enables browser-based MQTT connections. **QUIC** offers a modern UDP-based transport with built-in TLS 1.3 and multistream support.

### Authentication

The broker supports multiple authentication methods:

| Method | Description | Use Case |
|--------|-------------|----------|
| Password | Argon2id hashed passwords | Internal users |
| SCRAM-SHA-256 | Challenge-response, no password transmission | High security |
| JWT | Stateless token verification | Single IdP |
| Federated JWT | Multi-issuer with JWKS auto-refresh | Google, Keycloak, Azure AD |

```rust
use mqtt5::broker::BrokerConfig;
use mqtt5::broker::config::{AuthConfig, AuthMethod};

let config = BrokerConfig::default()
    .with_auth(AuthConfig {
        allow_anonymous: false,
        password_file: Some("passwd.txt".into()),
        auth_method: AuthMethod::Password,
        ..Default::default()
    });
```

Use `CompositeAuthProvider` to chain enhanced auth with a password fallback for internal service clients:

```rust
use mqtt5::broker::auth::{CompositeAuthProvider, PasswordAuthProvider};
use std::sync::Arc;

let primary = broker.auth_provider();
let fallback = Arc::new(PasswordAuthProvider::new());
let broker = broker.with_auth_provider(Arc::new(CompositeAuthProvider::new(primary, fallback)));
```

See [Authentication & Authorization Guide](../../AUTHENTICATION.md) for full details.

### Advanced Features

#### Change-Only Delivery

Reduces bandwidth for topics that frequently publish unchanged values (common with sensors).

```rust
use mqtt5::broker::config::{BrokerConfig, ChangeOnlyDeliveryConfig};

let config = BrokerConfig::new()
    .with_change_only_delivery(ChangeOnlyDeliveryConfig {
        enabled: true,
        topic_patterns: vec!["sensors/#".to_string(), "status/+".to_string()],
    });
```

**How it works:**
- Broker tracks last payload hash per topic per subscriber
- Messages only delivered when payload differs from last delivered value
- State persists across client reconnections
- Configured via topic patterns with wildcard support

**Bridge behavior:**
- Messages from bridges to local subscribers: change-only filtering applies
- Messages to bridges (outgoing): all messages forwarded (no filtering)

#### Load Balancer Mode

Redirects clients to backend brokers using MQTT v5 `UseAnotherServer` (0x9C), picking the backend from a hash of the client ID. Redirection only exists in MQTT 5: a 3.1.1 CONNACK cannot carry a Server Reference. An MQTT 3.1.1 client is refused with return code 0x03 (Server unavailable) and the broker logs a warning, so 3.1.1 clients must connect to a backend directly or through a TCP load balancer.

```bash
mqttv5 broker --host 0.0.0.0:1884 --allow-anonymous
mqttv5 broker --host 0.0.0.0:1885 --allow-anonymous

mqttv5 broker --config lb.json
```

```json
{
  "bind_addresses": ["0.0.0.0:1883"],
  "load_balancer": {
    "backends": ["mqtt://127.0.0.1:1884", "mqtt://127.0.0.1:1885"]
  }
}
```

Clients connecting to port 1883 receive a redirect and automatically reconnect to the assigned backend (up to 3 hops).

```rust
use mqtt5::broker::{MqttBroker, config::{BrokerConfig, LoadBalancerConfig}};

let config = BrokerConfig::new()
    .with_load_balancer(LoadBalancerConfig::new(vec![
        "mqtt://backend1:1883".into(),
        "mqtt://backend2:1883".into(),
    ]));

let mut broker = MqttBroker::with_config(config).await?;
broker.run().await?;
```

#### Broker Bridging

Connect two brokers together for message forwarding:

```rust
use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection};
use mqtt5::QoS;

let bridge_config = BridgeConfig::new("edge-to-cloud", "cloud-broker:1883")
    .add_topic("sensors/+/data", BridgeDirection::Out, QoS::AtLeastOnce)
    .add_topic("commands/+/device", BridgeDirection::In, QoS::AtLeastOnce)
    .add_topic("health/+/status", BridgeDirection::Both, QoS::AtMostOnce);
```

**Bridge Loop Prevention**

When using bidirectional bridges or complex multi-broker topologies, message loops can occur. The broker automatically detects and prevents loops using SHA-256 message fingerprints:

- Each message's fingerprint (hash of topic + payload + QoS + retain) is cached
- Duplicate fingerprints within the TTL window are dropped
- Default TTL: 60 seconds, default cache size: 10,000 fingerprints

```rust
use std::time::Duration;

let mut config = BridgeConfig::new("my-bridge", "remote:1883")
    .add_topic("data/#", BridgeDirection::Both, QoS::AtLeastOnce);

config.loop_prevention_ttl = Duration::from_secs(300);
config.loop_prevention_cache_size = 50000;
```

Or via JSON configuration:

```json
{
  "name": "my-bridge",
  "remote_address": "remote-broker:1883",
  "loop_prevention_ttl": "5m",
  "loop_prevention_cache_size": 50000,
  "topics": [...]
}
```

> **Note:** Legitimate duplicate messages (identical content sent within the TTL window) will also be blocked. Adjust TTL based on your use case.

#### Event Hooks

Monitor and react to broker events with custom handlers:

```rust
use mqtt5::broker::BrokerConfig;
use mqtt5::broker::events::{
    BrokerEventHandler, ClientConnectEvent, ClientPublishEvent, ClientDisconnectEvent,
    PublishAction,
};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

struct MetricsHandler;

impl BrokerEventHandler for MetricsHandler {
    fn on_client_connect<'a>(
        &'a self,
        event: ClientConnectEvent,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            println!("Client connected: {}", event.client_id);
        })
    }

    fn on_client_publish<'a>(
        &'a self,
        event: ClientPublishEvent,
    ) -> Pin<Box<dyn Future<Output = PublishAction> + Send + 'a>> {
        Box::pin(async move {
            println!("Message published to {}: {} bytes", event.topic, event.payload.len());
            if let Some(response_topic) = &event.response_topic {
                println!("  Response topic: {response_topic}");
            }
            if let Some(correlation_data) = &event.correlation_data {
                println!("  Correlation data: {} bytes", correlation_data.len());
            }
            PublishAction::Continue
        })
    }

    fn on_client_disconnect<'a>(
        &'a self,
        event: ClientDisconnectEvent,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            println!("Client disconnected: {} (reason: {:?})", event.client_id, event.reason);
        })
    }
}

let config = BrokerConfig::default()
    .with_event_handler(Arc::new(MetricsHandler));
```

Available hooks: `on_client_connect`, `on_client_subscribe`, `on_client_unsubscribe`, `on_client_publish`, `on_publish_refused`, `on_client_disconnect`, `on_retained_set`, `on_message_delivered`.

The `ClientPublishEvent` includes MQTT 5.0 request/response fields (`response_topic`, `correlation_data`) enabling event handlers to see where clients want responses sent and echo back correlation data.

The `ClientPublishEvent` also carries `roles`, the roles the publishing connection's credentials gave it (for example federated JWT roles), as they were when the publish arrived. Another connection of the same user has its own roles. To check a topic with the identity the broker authorized the publish with, for example a request's response topic, call `auth_provider.authorize_publish(event.identity(), topic)`, where `auth_provider` is `MqttBroker::auth_provider()`. `Identity::new(client_id, user_id)` has no roles and can give a different answer. Each connection authorizes with the provider that was current when it was accepted. Without a provider installed with `with_auth_provider`, connections accepted after a configuration reload use a provider built from the new configuration, but `auth_provider()` still returns the one built at startup, so for those connections the answers can differ (#529). An installed provider is kept across reloads and is what `auth_provider()` returns.

`on_publish_refused` receives a `ClientPublishRefusedEvent` for every publish the broker refuses by authorization, including the `$SYS` topics it refuses by default: a client PUBLISH at any QoS on MQTT 5 or 3.1.1, and a will, delayed or not (`is_will` is `true`). It carries the client id, user id, `roles` and `identity()`, the topic, payload, QoS, `reason_code` (`NotAuthorized`), `response_topic`, `correlation_data` and `user_properties`. For a client PUBLISH it fires before the broker sends the Not authorized acknowledgement or closes an MQTT 3.1.1 connection. The broker sends nothing more, so an application that wants to answer a refused request publishes an error reply to `response_topic` with the `correlation_data`. Like `on_client_publish`, the hook is awaited in the connection's task (in its own task for a delayed will), so a slow handler delays that connection: its Not authorized reply, or for a refused will its teardown and `on_client_disconnect`. For a delayed will refused while the broker shuts down, a slow handler holds up the shutdown's wait for pending wills, which gives up after 5 seconds.

### Configuration

#### Multi-Transport Broker

```rust
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::broker::config::{TlsConfig, WebSocketConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = BrokerConfig::default()
        .with_bind_address("0.0.0.0:1883".parse()?)
        .with_tls(
            TlsConfig::new("certs/server.crt".into(), "certs/server.key".into())
                .with_ca_file("certs/ca.crt".into())
                .with_bind_address("0.0.0.0:8883".parse()?)
        )
        .with_websocket(
            WebSocketConfig::default()
                .with_bind_address("0.0.0.0:8080".parse()?)
                .with_path("/mqtt")
        )
        .with_max_clients(10_000);

    let mut broker = MqttBroker::with_config(config).await?;

    println!("Multi-transport MQTT broker running:");
    println!("  TCP:       mqtt://localhost:1883");
    println!("  TLS:       mqtts://localhost:8883");
    println!("  WebSocket: ws://localhost:8080/mqtt");
    println!("  QUIC:      quic://localhost:14567");

    broker.run().await?;
    Ok(())
}
```

For a TLS-only deployment with no plaintext listener, clear `bind_addresses` and configure only the encrypted transports:

```rust
let config = BrokerConfig::default()
    .with_bind_addresses(Vec::new()) // no plaintext MQTT
    .with_tls(
        TlsConfig::new("certs/server.pem".into(), "certs/server.key".into())
            .with_bind_address("0.0.0.0:8883".parse()?),
    );
```

Load balancers that health-check with plain HTTP (for example AWS ALB) can probe the WebSocket and WSS listeners when a health path is set: `WebSocketConfig::default().with_health_path("/health")` answers `GET /health` and `HEAD /health` without a WebSocket upgrade with `200 OK` and closes the connection. Every other request still goes to the WebSocket handshake. The health path must start with `/` and differ from the WebSocket path.

The broker requires at least one client-facing listener (TCP, TLS, WebSocket, WSS, or QUIC); building with none configured returns an error.

#### `$SYS` Monitoring Topics

The broker publishes statistics (uptime, client counts, message and byte counters) to retained `$SYS/#` topics. Generation is on by default with a 10-second update interval. Both are configurable:

```rust
use mqtt5::broker::BrokerConfig;
use std::time::Duration;

// Slow the cadence down to once a minute
let config = BrokerConfig::default()
    .with_sys_topics_interval(Duration::from_secs(60));

// Or disable $SYS generation entirely (no retained $SYS traffic is produced)
let config = BrokerConfig::default()
    .with_sys_topics_enabled(false);
```

The equivalent config-file keys are `sys_topics_enabled` (bool) and `sys_topics_interval` (duration, e.g. `"60s"`).

By default clients cannot publish on `$SYS` or `$SYS/...`: the broker refuses such a PUBLISH as if the auth provider had denied it (Not authorized at QoS 1 and 2 on MQTT 5, a closed connection at QoS 1 and 2 on MQTT 3.1.1, dropped at QoS 0) and drops a will on those topics, whatever the auth provider or ACL allows. Other `$` topics are not restricted. An application that takes client requests on `$SYS` topics can let the auth provider and ACL decide instead:

```rust
let config = BrokerConfig::default()
    .with_allow_client_sys_publish(true);
```

The config-file key is `allow_client_sys_publish` (bool, default `false`). Changed by a configuration reload, it applies to connections accepted after the reload, and a delayed will follows the setting of the connection that set it.

## Client

The client library provides an async MQTT client designed for both IoT devices and cloud applications.

### Core Capabilities

The client speaks both **MQTT v5.0 and v3.1.1**, with **callback-based message handling** that automatically routes messages to registered handlers. Subscribe returns a `(packet_id, qos)` tuple for **cloud SDK compatibility** (AWS IoT, Azure IoT Hub). **Automatic reconnection** with exponential backoff keeps connections alive through network disruptions, while **client-side message queuing** buffers publishes during offline periods. The client validates broker responses and surfaces **reason code validation** for publish rejections (ACL denials, quota limits).

### Deferred acknowledgement

`subscribe_with_ack` delivers each inbound message with a move-only `AckToken` and withholds the acknowledgement (PUBACK for `QoS` 1, PUBREC for `QoS` 2) until the application calls `token.ack()`. The acknowledgement then means "processed" rather than "received", and the inbound Receive Maximum window becomes end-to-end backpressure: the broker stops sending once the application's unacknowledged messages fill the window. `token.reject(reason)` sends an error acknowledgement, and dropping the token auto-acknowledges with a reason code. The feature is MQTT 5.0 only (its session expiry and Receive Maximum preconditions cannot be signalled on v3.1.1) and opt-in through `ConnectOptions::with_deferred_ack(true)`, requiring a persistent session (clean start off, non-zero session expiry and Receive Maximum). Acknowledged messages are processed exactly once on a surviving session; rejected messages are at-least-once (per `[MQTT-4.3.3-9]`), so callbacks must be idempotent. See `examples/deferred_ack.rs`.

### QUIC Transport

```rust
use mqtt5::MqttClient;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = MqttClient::new("quic-client");

    client.connect("quic://broker.example.com:14567").await?;
    client.publish("sensors/temp", b"25.5").await?;
    client.disconnect().await?;

    Ok(())
}
```

#### Connection Migration (QUIC)

```rust
use mqtt5::MqttClient;

let client = MqttClient::new("mobile-client");
client.connect("quic://broker.example.com:14567").await?;

client.migrate().await?;
```

See the [QUIC Transport Guide](../../QUIC_IMPLEMENTATION_SPEC.md) for stream strategies, flow headers, and configuration details.

### AWS IoT

```rust
use mqtt5::{MqttClient, ConnectOptions};
use std::time::Duration;

let client = MqttClient::new("aws-iot-device-12345");

client.connect("mqtts://abcdef123456.iot.us-east-1.amazonaws.com:8883").await?;

let (packet_id, qos) = client.subscribe("$aws/things/device-123/shadow/update/accepted", |msg| {
    println!("Shadow update accepted: {:?}", msg.payload);
}).await?;

use mqtt5::validation::namespace::NamespaceValidator;

let validator = NamespaceValidator::aws_iot().with_device_id("device-123");

client.publish("$aws/things/device-123/shadow/update", shadow_data).await?;
```

AWS IoT features:

- AWS IoT endpoint detection
- Topic validation for AWS IoT restrictions and limits
- ALPN protocol support for AWS IoT
- Client certificate loading from bytes (PEM/DER formats)
- SDK compatibility: Subscribe method returns `(packet_id, qos)` tuple

### Publish Outcomes and the Offline Queue

A publish on a live connection returns `PublishResult::Sent(Delivery)` once it is written (`QoS` 0) or acknowledged (`QoS` 1/2). `Delivery::qos_used()` reports the `QoS` actually used, which is lower than requested when the server's Maximum `QoS` forced a downgrade.

A `QoS` 1/2 publish made while disconnected (with `queue_on_disconnect` enabled) returns `PublishResult::Queued(PublishHandle)`. The same happens when a `QoS` 1/2 publish was sent but the connection ended, the client disconnected, or no acknowledgement arrived within the acknowledgement wait: the message stays in flight with the session and is re-sent on the next connection. Either way it has not settled yet. The handle stays pending until the client reconnects (then it settles) or is dropped (then it resolves `Indeterminate(Abandoned)`); awaiting it yields exactly one `PublishOutcome`:

- `Delivered(Delivery)`: acknowledged, or written unconfirmed when downgraded to `QoS` 0
- `Rejected(PublishRejection)`: definitely not delivered (for example Retain Available 0 or Maximum Packet Size on the new connection)
- `Indeterminate(IndeterminateReason)`: may have been delivered (for example the session was lost before a `QoS` 2 PUBLISH was acknowledged with PUBREC, or an already-sent message no longer conforms to the resumed connection)

```rust
use mqtt5::{MqttClient, PublishOutcome, PublishResult};

async fn send(client: &MqttClient) -> Result<(), Box<dyn std::error::Error>> {
    match client.publish_qos1("telemetry", b"data").await? {
        PublishResult::Sent(delivery) => println!("sent at {:?}", delivery.qos_used()),
        PublishResult::Queued(handle) => match handle.await {
            PublishOutcome::Delivered(delivery) => println!("flushed at {:?}", delivery.qos_used()),
            PublishOutcome::Rejected(reason) => println!("not delivered: {reason:?}"),
            PublishOutcome::Indeterminate(reason) => println!("may have been delivered: {reason:?}"),
        },
    }
    Ok(())
}
```

An offline retained publish is rejected immediately when the last connection reported Retain Available 0, and an offline publish that already exceeds the last known Maximum Packet Size is rejected immediately with `PacketTooLarge`.

### Testing with Mock Client

```rust
use mqtt5::{Delivery, MockMqttClient, MqttClientTrait, PublishResult, QoS};

#[tokio::test]
async fn test_my_iot_function() {
    let mock = MockMqttClient::new("test-device");

    mock.set_connect_response(Ok(())).await;
    mock.set_publish_response(Ok(PublishResult::Sent(Delivery::AtLeastOnce { packet_id: 123 }))).await;

    my_iot_function(&mock).await.unwrap();

    let calls = mock.get_calls().await;
    assert_eq!(calls.len(), 2);
}

async fn my_iot_function<T: MqttClientTrait>(client: &T) -> Result<(), Box<dyn std::error::Error>> {
    client.connect("mqtt://broker").await?;
    client.publish_qos1("telemetry", b"data").await?;
    Ok(())
}
```

### Keepalive Configuration

```rust
use mqtt5::ConnectOptions;
use mqtt5::types::KeepaliveConfig;
use std::time::Duration;

let options = ConnectOptions::new("client-id")
    .with_keep_alive(Duration::from_secs(30))
    .with_keepalive_config(KeepaliveConfig::new(75, 200));
```

`KeepaliveConfig` controls ping timing and timeout tolerance:
- `ping_interval_percent`: when to send PINGREQ (default 75% of keep_alive)
- `timeout_percent`: how long to wait for PINGRESP (default 150%, use 200%+ for high-latency)

## OpenTelemetry

Distributed tracing with OpenTelemetry support:

```toml
[dependencies]
mqtt5 = { version = "0.56", features = ["opentelemetry"] }
```

- W3C trace context propagation via MQTT user properties
- Span creation for publish/subscribe operations
- Bridge trace context forwarding
- Publisher-to-subscriber observability

```rust
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::telemetry::TelemetryConfig;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let telemetry_config = TelemetryConfig::new("mqtt-broker")
        .with_endpoint("http://localhost:4317")
        .with_sampling_ratio(1.0);

    let config = BrokerConfig::default()
        .with_bind_address(([127, 0, 0, 1], 1883))
        .with_opentelemetry(telemetry_config);

    let mut broker = MqttBroker::with_config(config).await?;
    broker.run().await?;
    Ok(())
}
```

See `crates/mqtt5/examples/broker_with_opentelemetry.rs` for a complete example.

## Transport URLs

| Transport | URL Format | Port |
|-----------|------------|------|
| TCP | `mqtt://host:port` | 1883 |
| TLS | `mqtts://host:port` | 8883 |
| WebSocket | `ws://host:port/path` | 8080 |
| QUIC | `quic://host:port` | 14567 |

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your option.
