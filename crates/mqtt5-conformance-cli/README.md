# mqtt5-conformance-cli

Standalone CLI runner for the MQTT v5.0 conformance test suite. Runs the conformance tests against any MQTT v5.0 broker described by a TOML descriptor file.

## Installation

```bash
cargo build --profile conformance -p mqtt5-conformance-cli
# Binary: ./target/conformance/mqtt5-conformance
```

The `conformance` profile keeps `panic = "unwind"`. The release profile aborts on panic, which would stop the whole run at the first failing test, so a binary built that way exits with an error.

## Usage

Run against the built-in in-process broker:

```bash
./target/conformance/mqtt5-conformance
```

Run against an external broker:

```bash
./target/conformance/mqtt5-conformance --sut tests/fixtures/mosquitto-2.x.toml
```

Run the client tests against the in-process mqtt5 client:

```bash
./target/conformance/mqtt5-conformance --client mqtt5
```

Run the client tests against a client behind an adapter process (see [Client Adapter Protocol](#client-adapter-protocol)):

```bash
./target/conformance/mqtt5-conformance --client-adapter ./my-client-adapter
```

Generate a JSON conformance report:

```bash
./target/conformance/mqtt5-conformance --sut sut.toml --report report.json
```

Filter tests by name substring:

```bash
./target/conformance/mqtt5-conformance connect
```

List all tests without running them:

```bash
./target/conformance/mqtt5-conformance --list
```

## CLI Arguments

| Argument | Description |
|----------|-------------|
| `--sut <path>` | Path to a TOML file describing the System Under Test. If omitted, uses the built-in in-process mqtt-lib broker with WebSocket support. |
| `--client <name>` | Run the client tests instead of the broker tests. The only built-in client is `mqtt5`, the in-process mqtt5 client. Cannot be combined with `--sut` or `--client-adapter`. |
| `--client-adapter <program>` | Run the client tests against the client that `program` drives, following the [Client Adapter Protocol](#client-adapter-protocol). Cannot be combined with `--sut` or `--client`. |
| `--report <path>` | Write a JSON conformance report to this path after the test run completes. In client mode its `capabilities` object lists the client adapter's name and capabilities. |
| All other args | Forwarded to the `libtest_mimic` test harness. Supports `--list`, `--ignored`, `--nocapture`, name substring filters, and all standard test flags. |

## SUT Descriptor Format

The SUT descriptor is a TOML file that tells the runner how to reach the broker and what it supports. See `tests/fixtures/external-mqtt5.toml` for a fully annotated reference template, and [BROKER_SETUP.md](../mqtt5-conformance/BROKER_SETUP.md) for step-by-step broker configuration guides.

```toml
# Human-readable broker identifier shown in reports
name = "my-broker"

# TCP address (scheme: "mqtt" or bare host:port)
address = "mqtt://127.0.0.1:1883"

# TLS address (scheme: "mqtts"); empty string = not available
tls_address = "mqtts://127.0.0.1:8883"

# WebSocket address (scheme: "ws" or "wss"); empty string = not available
ws_address = "ws://127.0.0.1:8080/mqtt"

[capabilities]
# Spec-advertised values (from CONNACK properties)
max_qos = 2                              # u8: 0, 1, or 2 [default: 2]
retain_available = true                   # bool [default: true]
wildcard_subscription_available = true    # bool [default: true]
subscription_identifier_available = true  # bool [default: true]
shared_subscription_available = true      # bool [default: true]
topic_alias_maximum = 65535              # u16 [default: 65535]
server_keep_alive = 0                    # u16: 0 = no Server Keep Alive [default: 0]
server_receive_maximum = 65535           # u16 [default: 65535]
maximum_packet_size = 268435456          # u32 [default: 268435456]
assigned_client_id_supported = true       # bool [default: true]

# Broker-imposed limits
max_clients = 0                           # u32, 0 = unlimited [default: 0]
max_subscriptions_per_client = 0          # u32, 0 = unlimited [default: 0]
session_expiry_interval_max_secs = 4294967295  # u32 [default: u32::MAX]
enforces_inbound_receive_maximum = true   # bool [default: true]

# Broker-specific behaviors
injected_user_properties = []             # string[] [default: []]
auth_failure_uses_disconnect = false      # bool [default: false]
unsupported_property_behavior = "DisconnectMalformed"  # string [default: "DisconnectMalformed"]
shared_subscription_distribution = "RoundRobin"        # string [default: "RoundRobin"]

# Access control
acl = false                               # bool [default: false]

[capabilities.transports]
tcp = true          # bool [default: true]
tls = false         # bool [default: false]
websocket = false   # bool [default: false]
quic = false        # bool [default: false]

[capabilities.enhanced_auth]
methods = []        # string[] of supported auth methods [default: []]

[capabilities.hooks]
restart = false     # bool: broker can be restarted between tests [default: false]
cleanup = false     # bool: broker state can be cleaned up [default: false]

[hooks]
restart_command = ""   # shell command to restart the broker
cleanup_command = ""   # shell command to clean up broker state
```

Fields not present in the TOML file use their defaults. Most defaults are permissive (max values, features enabled), so you only need to declare fields where your broker diverges from the protocol maximums.

## Capability-Based Skipping

Each conformance test declares its requirements via `requires = [...]` in the `#[conformance_test]` attribute. At startup, the CLI evaluates every test's requirements against the SUT's declared capabilities:

- **All requirements met** — test runs normally
- **Any requirement unmet** — test is marked as "ignored" with a label showing the missing capability (e.g., `[missing: transport.tls]`)

Ignored tests appear in the report but do not count as failures. This allows the same test suite to validate brokers with different feature sets without false negatives.

## Client Adapter Protocol

An adapter is a program that wraps one MQTT client library so the client tests can drive it. The suite plays the broker: each test accepts the client's TCP connection on a local port, reads its packets and answers with scripted bytes. The adapter only has to run the client operations the test asks for.

The suite starts `program` with no arguments and talks to it over its standard input and output, one JSON object per line. Anything else the adapter writes, such as logs, goes to standard error.

- At startup the suite runs the adapter once, reads its `hello` line for the name and capabilities, and closes its input. This start waits up to 120 seconds for `hello`, because the first start of a freshly built binary can be slow. The adapters started for each client send `hello` first as well, and the suite skips it.
- For every client a test creates, the suite starts a new adapter process. The first request is `create`, with the client's settings. When the test drops the client, the suite closes the adapter's input; the adapter then disconnects its client and exits. An adapter still running 5 seconds later is killed. Only the started process is killed, so an adapter that is a wrapper script should start the client with `exec`.
- Every request has an `id`, and the adapter answers each one with a `reply` carrying that `id`. Requests can overlap, because a test can start a call and act as the broker while it runs, so replies may come in any order. The suite waits 60 seconds for each reply, and a request left unanswered fails the test. A `create` answered with `error` also fails the test, since the client would not have the settings the test asked for.
- The adapter reports each application message its client receives with a `message` line, whenever it arrives.
- A line the suite cannot read fails the test, so an adapter must not drop or garble a message it cannot encode.

`bin/client_adapter.rs` in `mqtt5-conformance` is the adapter for the mqtt5 client, built as `mqtt5-conformance-client-adapter`, and the `client_adapter` integration test runs every client test through it.

### Adapter output

The first line is `hello`. `capabilities` lists the client requirements the client supports: `client.automatic_reconnect`, `client.offline_queue`, `client.enhanced_auth` and `client.deferred_ack`. Tests that need a capability the adapter does not list are skipped, and an unknown label is an error.

```json
{"type":"hello","name":"mqtt5","capabilities":["client.automatic_reconnect","client.offline_queue","client.enhanced_auth","client.deferred_ack"]}
```

A reply holds either `ok` with the operation's result or `error` with a message:

```json
{"type":"reply","id":2,"result":{"ok":false}}
{"type":"reply","id":3,"result":{"error":"connection refused"}}
```

A received message has the topic, the payload as an array of byte values, and `deferred`: `null`, or for a message received on a deferred subscription, a number that a later `settle` request names.

```json
{"type":"message","topic":"sensors/1","payload":[104,105],"deferred":null}
```

### Requests

Each request is an object with `id`, `op` and the operation's fields. Byte strings are arrays of byte values, durations are `{"secs":N,"nanos":N}`, and the suite always sends every field, with `null` for an optional value that is not set.

| `op` | Fields | `ok` result |
|------|--------|-------------|
| `create` | `spec`: the client's settings, below | `null` |
| `connect` | `url`, such as `mqtt://127.0.0.1:40123` | `{"session_present":bool}`, from the CONNACK |
| `publish` | `topic`, `payload`, `spec`: `{"qos":0-2,"retain":bool,"topic_alias":N,"response_topic":"...","content_type":"...","subscription_identifiers":[N]}` | `"completed"` when the client sent it on the live connection (acknowledged, for QoS 1 and 2), `"pending"` when the client queued it to send later, for example while offline |
| `subscribe` | `filter`, `qos` | `null` once the SUBACK arrived |
| `subscribe_deferred` | `filter`, `qos` | `null`. The client must not acknowledge messages from this subscription until a `settle` names them |
| `settle` | `ids`: `deferred` numbers, `settle`: `"ack"` or `{"reject":reason_code}` | the number of messages settled |
| `unsubscribe` | `filter` | `null` once the UNSUBACK arrived |
| `disconnect` | | `null` |
| `reauthenticate` | | `null` once the enhanced re-authentication completed |
| `is_connected` | | `bool` |

An operation the client cannot perform, or that fails, gets an `error` reply, and so does a request the adapter cannot read. Tests take the `settle` count as the number of messages settled, and an `error` reply to `settle` or `is_connected` fails the test.

The `spec` of `create` has these fields:

| Field | Meaning |
|-------|---------|
| `client_id` | Client Identifier |
| `keep_alive` | Keep Alive, a duration |
| `clean_start` | Clean Start flag |
| `session_expiry_interval` | Session Expiry Interval in seconds, or `null` to leave it out |
| `reconnect_delay` | `null` for no automatic reconnect, or `[initial, max]` durations of the reconnect backoff |
| `will` | `null`, or `{"topic":"...","payload":[...],"qos":0-2}` |
| `credentials` | `null`, or `["user name", [password bytes]]` |
| `authentication` | `null`, or the enhanced authentication script: `{"method":"...","initial_response":[...],"challenge_response":[...],"abort_after_challenges":N}`. The client sends `initial_response` as the CONNECT's Authentication Data, answers every AUTH challenge with `challenge_response`, and aborts once it has answered `abort_after_challenges` challenges since the last `connect` |
| `announce_authentication_method` | When `false`, the CONNECT must leave out the Authentication Method even though `authentication` is set |
| `request_problem_information` | Request Problem Information, or `null` to leave it out |
| `receive_maximum`, `topic_alias_maximum`, `maximum_packet_size` | The CONNECT properties, or `null` to leave them out |
| `deferred_ack` | Whether the client holds acknowledgements of messages on deferred subscriptions until they are settled |

A short exchange, with the adapter's lines marked `<` and the `create` spec shortened to a few of its fields (the suite sends all of them):

```text
> {"id":1,"op":"create","spec":{"client_id":"c1","keep_alive":{"secs":60,"nanos":0},"clean_start":true,"deferred_ack":false,"announce_authentication_method":true}}
< {"type":"hello","name":"mqtt5","capabilities":[...]}
< {"type":"reply","id":1,"result":{"ok":null}}
> {"id":2,"op":"connect","url":"mqtt://127.0.0.1:40123"}
< {"type":"reply","id":2,"result":{"ok":{"session_present":false}}}
```

## Report Format

When `--report <path>` is provided, the CLI writes a JSON file with this structure:

```json
{
  "summary": {
    "passed": 175,
    "failed": 0,
    "ignored": 8,
    "filtered_out": 0,
    "measured": 0
  },
  "capabilities": {
    "max_qos": 2,
    "retain_available": true,
    "wildcard_subscription_available": true,
    "subscription_identifier_available": true,
    "shared_subscription_available": true,
    "injected_user_properties": ["x-mqtt-sender", "x-mqtt-client-id"]
  },
  "tests": [
    {
      "name": "connect_first_packet_must_be_connect",
      "module_path": "mqtt5_conformance::conformance_tests::section3_connect",
      "file": "src/conformance_tests/section3_connect.rs",
      "line": 42,
      "ids": ["MQTT-3.1.0-1"],
      "status": "passed",
      "failure": null,
      "unmet_requirement": null
    },
    {
      "name": "websocket_binary_frames",
      "module_path": "mqtt5_conformance::conformance_tests::section6_websocket",
      "file": "src/conformance_tests/section6_websocket.rs",
      "line": 10,
      "ids": ["MQTT-6.0.0-1"],
      "status": "skipped",
      "failure": null,
      "unmet_requirement": "transport.websocket"
    }
  ]
}
```

| Field | Description |
|-------|-------------|
| `summary` | Aggregate pass/fail/ignore/filter counts from the test run |
| `capabilities` | Snapshot of the SUT's declared capabilities; with `--client`, the client name and the client requirement strings it supports under `supported` |
| `tests` | Per-test entries with conformance IDs, source location, and outcome |
| `status` | `"passed"`, `"failed"`, `"skipped"` (requirement unmet) or `"not_run"` (filtered out) |
| `failure` | The panic message of a failed test, or `null` |
| `unmet_requirement` | The first unmet requirement string, or `null` if all requirements met |

## CI Integration

```bash
cargo build --profile conformance -p mqtt5-conformance-cli
./target/conformance/mqtt5-conformance --sut sut.toml --report conformance.json
```

The CLI exits with code 0 if all non-skipped tests pass, nonzero otherwise.
