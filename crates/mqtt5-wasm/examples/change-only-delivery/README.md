# Change-Only Delivery Demo

This example demonstrates the **change-only delivery** feature where the broker only delivers messages when the payload differs from the last delivered value to that subscriber.

## What is Change-Only Delivery?

Change-only delivery is a broker-configured feature that reduces bandwidth for topics that frequently publish unchanged values (common with sensors). When enabled for specific topic patterns:

1. The broker tracks the last payload hash per topic per subscriber
2. When a new message arrives, it's only delivered if the payload has changed
3. Duplicate payloads are silently dropped, saving bandwidth

## Running the Example

1. Build the WASM package with the `broker` feature, which also enables `client`:
   ```bash
   cd crates/mqtt5-wasm
   CARGO_PROFILE_RELEASE_OPT_LEVEL=z wasm-pack build --target web --out-dir examples/change-only-delivery/pkg --features broker
   ```

2. Serve the example:
   ```bash
   cd examples/change-only-delivery
   python3 -m http.server 8080
   ```

3. Open http://localhost:8080 in your browser

## How the Demo Works

- The broker is configured with change-only delivery enabled for the `sensors/#` pattern
- A subscriber subscribes to `sensors/#` (change-only mode is automatically enabled)
- A publisher publishes to `sensors/temperature`
- Only messages with changed payloads are delivered to the subscriber

## Try It

1. Click "Publish Same Value" multiple times - notice only the first message is received
2. Click "Publish Different Value" - the new value is delivered immediately
3. Watch the statistics to see how many messages were published vs delivered

## Configuration

Change-only delivery is configured on the broker:

```javascript
const config = new BrokerConfig();
config.changeOnlyDeliveryEnabled = true;
config.addChangeOnlyDeliveryPattern('sensors/#');
config.addChangeOnlyDeliveryPattern('telemetry/+/status');
```

Any subscription that matches a change-only pattern will automatically use change-only mode.
