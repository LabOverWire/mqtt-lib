# mqtt5-conformance

Vendor-neutral MQTT v5.0 conformance test suite that validates any broker against the OASIS specification.

## Features

- **Conformance tests** covering MQTT v5.0 sections 1, 3, 4, and 6
- **All 251 normative statements** of OASIS MQTT v5.0 tracked in `conformance.toml` with
  per-statement coverage status
- **Manifest guards** in `tests/manifest_load.rs` assert that every tracked ID is a real v5.0
  statement, that no statement is missing, that every cited test resolves in the registry and
  declares the statement, that every statement a test declares cites the test back, and that each
  statement's recorded text corresponds to the OASIS statement of that ID. Known pre-existing text
  drift is baselined in `known-text-drift.txt`; the guard fails on any new drift and on any listed
  entry that is repaired without being delisted, so the file can only shrink
- **Two execution modes**: in-process via `cargo test` or against any external broker via the CLI
- **Client mode**: the suite plays a scripted broker over raw bytes and checks what the client under test sends and how it reacts, through a small per-client adapter
- **Capability-based skipping**: tests declare requirements; the runner skips tests the SUT cannot support
- **Raw TCP packet builder** for malformed and edge-case protocol testing
- **CLI with JSON reports** for CI integration and cross-vendor comparison

## Quick Start

Run conformance tests against the built-in in-process broker:

```bash
cargo test -p mqtt5-conformance --features inprocess-fixture --lib
```

Build the standalone CLI runner:

```bash
cargo build --profile conformance -p mqtt5-conformance-cli
```

Run against an external broker:

```bash
./target/conformance/mqtt5-conformance --sut tests/fixtures/mosquitto-2.x.toml
```

Run the client tests against the in-process mqtt5 client:

```bash
./target/conformance/mqtt5-conformance --client mqtt5
```

Run the client tests against another client, through an adapter program that speaks the [client adapter protocol](../mqtt5-conformance-cli/README.md#client-adapter-protocol):

```bash
./target/conformance/mqtt5-conformance --client-adapter ./my-client-adapter
```

Generate a JSON conformance report:

```bash
./target/conformance/mqtt5-conformance --sut sut.toml --report report.json
```

## Testing Your Own Broker

1. **Create a SUT descriptor** — copy `tests/fixtures/external-mqtt5.toml` (the fully annotated reference template) and adjust addresses and capabilities to match your broker. See [BROKER_SETUP.md](BROKER_SETUP.md) for step-by-step configuration guides for Mosquitto, EMQX, and HiveMQ CE.

2. **Start your broker** — ensure it is listening on the addresses declared in the descriptor.

3. **Run the CLI**:
   ```bash
   ./target/conformance/mqtt5-conformance --sut your-broker.toml --report results.json
   ```

4. **Review results** — tests whose requirements exceed your broker's capabilities are skipped automatically. See the [CLI README](../mqtt5-conformance-cli/README.md) for the full SUT descriptor schema and report format.

## Test Organization

Tests are organized by MQTT v5.0 specification section. The 24 broker test modules live in `src/conformance_tests/`:

| Module | Section | Scope |
|--------|---------|-------|
| `section1_data_repr` | 1 | Data representation, UTF-8 |
| `section3_connect` | 3.1 | CONNECT packet |
| `section3_connect_extended` | 3.1 | CONNECT edge cases, will messages, keep-alive |
| `section3_connack` | 3.2 | CONNACK packet |
| `section3_max_packet_size` | 3.1, 3.2, 3.4 | Maximum Packet Size enforcement |
| `section3_offline_delivery` | 3.3, 3.8, 4.8 | Messages queued for an offline session |
| `section3_publish` | 3.3 | PUBLISH packet basics |
| `section3_publish_advanced` | 3.3 | PUBLISH properties and user properties |
| `section3_publish_alias` | 3.3 | Topic alias handling |
| `section3_publish_flow` | 3.3 | PUBLISH flow control |
| `section3_qos_ack` | 3.4-3.7 | PUBACK, PUBREC, PUBREL, PUBCOMP |
| `section3_subscribe` | 3.8-3.9 | SUBSCRIBE, SUBACK |
| `section3_unsubscribe` | 3.10-3.11 | UNSUBSCRIBE, UNSUBACK |
| `section3_ping` | 3.12-3.13 | PINGREQ, PINGRESP |
| `section3_disconnect` | 3.14 | DISCONNECT packet |
| `section3_final_conformance` | 3 | Cross-cutting packet rules |
| `section4_qos` | 4.3-4.4 | QoS delivery guarantees |
| `section4_flow_control` | 4.9 | Flow control |
| `section4_topic` | 4.7-4.8 | Topic names and filters |
| `section4_shared_sub` | 4.8.2 | Shared subscriptions |
| `section4_enhanced_auth` | 4.12 | Enhanced authentication |
| `section4_error_handling` | 4.13 | Error handling |
| `section6_websocket` | 6 | WebSocket conformance |
| `deferred_ack` | 3.3.4, 4.9 | Broker behaviour the client deferred-ack feature relies on |

The client test modules live in `src/client_conformance_tests/`:

| Module | Section | Scope |
|--------|---------|-------|
| `section1_data_repr` | 1.5 | UTF-8 strings and variable byte integers the client sends and receives |
| `section2_packet_format` | 2 | Fixed header flags, packet identifiers, property length |
| `section3_connect` | 3.1 | CONNECT encoding, keep alive, Clean Start and session resume, request problem information, enhanced auth |
| `section3_connack` | 3.2 | How the client obeys the capabilities a CONNACK announces, and Session Present 0 |
| `section3_publish` | 3.3 | PUBLISH the client sends and inbound PUBLISH it must refuse or resolve |
| `section3_qos_ack` | 3.4-3.7 | PUBACK, PUBREC and PUBCOMP the client sends |
| `section3_subscribe` | 3.6, 3.8, 3.10 | SUBSCRIBE, UNSUBSCRIBE and PUBREL wire format, SUBACK matching |
| `section3_disconnect` | 3.14 | DISCONNECT the client sends, and closing the connection after it |
| `section3_auth` | 3.15 | AUTH reserved flags and the Reason Codes of a re-authentication |
| `section4_qos` | 4.3-4.5 | QoS 1 and QoS 2 sender and receiver rules, first transmission DUP, packet identifier reuse |
| `section4_ordering` | 4.4, 4.6 | Acknowledgement order, and resend order after a session resumes |
| `section4_topics` | 4.7, 4.8.2 | Topic Names, Topic Filters and Shared Subscription filters the client must not send |
| `section4_flow_control` | 3.3.4, 4.9 | Receive Maximum, send quota, and other packets at a send quota of zero |
| `section4_enhanced_auth` | 4.12 | AUTH Reason Codes and Authentication Method in the connect and in a re-authentication, no AUTH without a method, and closing after a failed re-authentication |
| `section4_error_handling` | 4.13 | Closing the connection after a malformed packet, a refusing CONNACK or a server DISCONNECT |

`tests/` holds `manifest_load.rs`, which checks the manifest against the registry, and 8 files of plain tokio tests run by `cargo test`.

## Writing Conformance Tests

Each test is an async function annotated with `#[conformance_test]`:

```rust
use mqtt5_conformance_macros::conformance_test;
use mqtt5_conformance::sut::SutHandle;

#[conformance_test(
    ids = ["MQTT-3.1.0-1"],
    requires = ["transport.tcp"],
)]
async fn connect_first_packet_must_be_connect(sut: SutHandle) {
    let mut raw = RawMqttClient::connect_tcp(sut.expect_tcp_addr())
        .await
        .unwrap();

    raw.send_raw(&RawPacketBuilder::publish_without_connect())
        .await
        .unwrap();

    assert!(
        raw.expect_disconnect(TIMEOUT).await,
        "[MQTT-3.1.0-1] Server must disconnect client that sends non-CONNECT first"
    );
}
```

The function must be `async`, take exactly one parameter `sut: SutHandle`, and return `()`. See the [macros README](../mqtt5-conformance-macros/README.md) for parameter details, requirement string reference, and generated output.

A client test uses `#[client_conformance_test]` and takes a `ClientSutHandle`. It starts a `ScriptedBroker`, has the client connect to it, and checks the raw packets the client sends:

```rust
#[client_conformance_test(ids = ["MQTT-3.2.2-14"])]
async fn retain_available_0_client_must_not_send_retain(sut: ClientSutHandle) {
    let mut s = start(
        &sut,
        ConnectSpec::new("ra0"),
        false,
        &property_u8(PROP_RETAIN_AVAILABLE, 0),
    )
    .await;
    s.result.as_ref().unwrap();
    let spec = PublishSpec {
        retain: true,
        ..PublishSpec::default()
    };
    let result = s.client.publish("r/t", b"x", spec).await;
    if let Some(packet) = s.conn.next_of_type(PUBLISH, Duration::from_secs(1)).await {
        assert!(
            !parse_publish(&packet).retain,
            "[MQTT-3.2.2-14] client sent PUBLISH with RETAIN=1 after CONNACK Retain Available=0 (publish returned {result:?})"
        );
    }
}
```

## Requirement Strings

Tests declare capability requirements via the `requires` parameter. The runner skips tests whose requirements the SUT cannot satisfy.

| String | Description |
|--------|-------------|
| `transport.tcp` | TCP transport available |
| `transport.tls` | TLS transport available |
| `transport.websocket` | WebSocket transport available |
| `transport.quic` | QUIC transport available |
| `max_qos>=0` | QoS 0 supported (always true) |
| `max_qos>=1` | QoS 1 or higher supported |
| `max_qos>=2` | QoS 2 supported |
| `retain_available` | Retained messages supported |
| `wildcard_subscription_available` | Wildcard topic filters supported |
| `subscription_identifier_available` | Subscription identifiers supported |
| `shared_subscription_available` | Shared subscriptions supported |
| `enhanced_auth.<METHOD>` | Specific enhanced auth method supported |
| `hooks.restart` | Broker restart hook available |
| `hooks.cleanup` | Broker cleanup hook available |
| `acl` | Topic-level access control supported |
| `assigned_client_id_supported` | Server assigns a Client Identifier when the client sends an empty one |
| `strict_client_id_charset` | Server rejects Client Identifiers with characters outside 0-9, a-z, A-Z |
| `dollar_sys_publish` | Server lets clients publish to `$`-prefixed topics |
| `sys_topics_published` | Server publishes retained `$SYS` topics of its own |
| `no_server_keep_alive` | Server sends no Server Keep Alive in CONNACK |

Client tests take their own requirement strings, checked against the client adapter's `ClientCapabilities`:

| String | Description |
|--------|-------------|
| `client.automatic_reconnect` | The client reconnects on its own after the connection drops |
| `client.offline_queue` | The client queues publishes made while it is disconnected |
| `client.enhanced_auth` | The client runs a scripted enhanced authentication exchange and can re-authenticate |
| `client.deferred_ack` | The client can hold the acknowledgement of a delivered message until the test settles it |

## Conformance Profiles

`profiles.toml` defines minimum capability sets for broker classes. Profiles are reference configurations — they document what a broker at a given tier must support, and can be used to validate that a SUT meets a profile's minimum bar.

| Profile | Description |
|---------|-------------|
| `core-broker` | Minimal spec-compliant broker. TCP only, no shared subscriptions, no ACL, no hooks. |
| `core-broker-tls` | Core broker with TLS transport enabled. |
| `full-broker` | Feature-complete broker. All transports except QUIC, shared subscriptions, ACL, SCRAM-SHA-256, lifecycle hooks. |

## Architecture

### SutHandle

The `SutHandle` enum abstracts over `InProcess` (in-process mqtt-lib broker) and `External` (any broker described by a TOML descriptor). Tests receive a `SutHandle` and never know which backend they run against.

### TestClient

`TestClient` provides a high-level API for conformance tests: connect, publish, subscribe, receive messages. It wraps either the mqtt5 client library (in-process) or a raw MQTT v5 protocol implementation (external). `Subscription` handles collect received messages and support timeout-based assertions.

### RawMqttClient and RawPacketBuilder

`RawMqttClient` operates at the TCP byte level, bypassing client-side validation. `RawPacketBuilder` constructs both valid and deliberately malformed MQTT v5.0 packets. Together they test broker rejection behavior for protocol violations.

### Registry

Tests self-register at link time via `linkme::distributed_slice`. The `CONFORMANCE_TESTS` slice collects all `ConformanceTest` entries across the workspace with zero runtime cost. The CLI iterates over this slice to discover and run tests.

### Client SUT mode

`--client mqtt5` runs only the client tests, against the in-process mqtt5 client; without it the CLI runs only the broker tests. A client is plugged in through two traits in `client_sut.rs`: `ClientSut` creates a client from a `ConnectSpec` and reports its `ClientCapabilities`, and `ClientUnderTest` exposes connect, publish, subscribe, a subscribe whose acknowledgements the test settles, all at once or newest first, unsubscribe, disconnect, re-authenticate, the connection state and the messages received. The tests drive the client through these calls and play the broker side with `ScriptedBroker`, which accepts the client's TCP connection and reads and writes raw packets.

`--client-adapter <program>` runs the same tests against a client in another process, in any language. `ExternalClientSut` in `client_adapter.rs` starts one `program` process per client and sends each `ClientUnderTest` call to it as a JSON line; the adapter answers each call and reports the messages its client receives. The protocol is in the [CLI README](../mqtt5-conformance-cli/README.md#client-adapter-protocol). `mqtt5-conformance-client-adapter` (`src/bin/client_adapter.rs`) is the adapter for the mqtt5 client, and `tests/client_adapter.rs` runs every client test through it.

### Capability Gating

Each `ConformanceTest` carries a `requires` array of `Requirement` values. Before running a test, the runner checks each requirement against the SUT's `Capabilities`. If any requirement fails, the test is skipped with a label identifying the missing capability.

## Crate Structure

| File | Purpose |
|------|---------|
| `lib.rs` | Public API surface and module exports |
| `sut.rs` | `SutDescriptor`, `SutHandle`, TOML parsing, address accessors |
| `capabilities.rs` | `Capabilities` struct, `Requirement` enum, `TransportSupport`, `EnhancedAuthSupport`, `HookSupport` |
| `registry.rs` | `ConformanceTest` record, `TestKind` (server or client runner), `CONFORMANCE_TESTS` distributed slice |
| `client_sut.rs` | `ClientSut` and `ClientUnderTest` adapter traits, `ConnectSpec`, `PublishSpec`, `ClientCapabilities`, the in-process mqtt5 adapter |
| `client_adapter.rs` | The client adapter protocol, `ExternalClientSut` for clients in another process, and the protocol server behind `mqtt5-conformance-client-adapter` |
| `scripted_broker.rs` | `ScriptedBroker` and `BrokerConnection` (the broker side of client tests), packet builders |
| `skip.rs` | `skip_if_missing()` evaluator, `SkipReason` |
| `test_client/` | `TestClient` enum, `Subscription`, `ReceivedMessage`, in-process and raw backends |
| `raw_client.rs` | `RawMqttClient` (byte-level transport), `RawPacketBuilder` (packet construction) |
| `transport.rs` | `Transport` trait, `TcpTransport` |
| `packet_parser.rs` | `ParsedProperties`, CONNACK/PUBLISH/SUBACK parsers, variable-length integer decoder |
| `assertions.rs` | Reusable assertion helpers for CONNACK reason codes, SUBACK codes, DISCONNECT, PUBLISH matching |
| `harness.rs` | `ConformanceBroker` — in-process broker fixture with random port binding |
| `manifest.rs` | `ConformanceManifest` — TOML-based statement tracking, coverage statistics |
| `report.rs` | `ConformanceReport` — text and JSON report generation |
| `conformance_tests/` | 24 broker test modules organized by specification section |
| `client_conformance_tests/` | 15 client test modules organized by specification section |
