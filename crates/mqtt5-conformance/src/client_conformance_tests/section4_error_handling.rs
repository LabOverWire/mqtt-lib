use super::common::{begin, finish, inject_after_subscribe, read_connect, start, still_connected};
use super::section1_data_repr::surrogate_topic_publish;
use crate::client_conformance_test;
use crate::client_sut::{ClientSutHandle, ConnectSpec};
use crate::scripted_broker::{connack_with_reason, disconnect};
use std::time::Duration;

/// [MQTT-1.5.4-1] [MQTT-4.13.2-1] After a Malformed Packet the Client closes
/// the Network Connection.
#[client_conformance_test(ids = ["MQTT-1.5.4-1", "MQTT-4.13.2-1"])]
async fn network_connection_closed_after_malformed_packet(sut: ClientSutHandle) {
    let outcome =
        inject_after_subscribe(&sut, "close-after-malformed", &surrogate_topic_publish()).await;
    assert!(
        outcome.close.closed,
        "[MQTT-4.13.2-1] after a Malformed Packet the client left the network connection open for 3s (is_connected={}, DISCONNECT reason {:?})",
        outcome.still_connected,
        outcome.close.disconnect_reason
    );
}

/// [MQTT-4.13.2-1] A CONNACK with Reason Code 0x87 fails the connect, and the
/// Client closes the Network Connection.
#[client_conformance_test(ids = ["MQTT-4.13.2-1"])]
async fn network_connection_closed_after_refusing_connack(sut: ClientSutHandle) {
    let mut pending = begin(&sut, ConnectSpec::new("close-after-connack")).await;
    read_connect(&mut pending.conn).await;
    pending
        .conn
        .send(&connack_with_reason(false, 0x87, &[]))
        .await
        .unwrap();
    let close = pending.conn.observe_close(Duration::from_secs(3)).await;
    let result = finish(pending.connecting).await;
    assert!(
        result.is_err(),
        "a CONNACK 0x87 must fail the connect: {result:?}"
    );
    assert!(
        close.closed,
        "[MQTT-4.13.2-1] after CONNACK 0x87 the client left the network connection open for 3s"
    );
}

/// [MQTT-4.13.2-1] After a Server DISCONNECT with Reason Code 0x8E the Client
/// closes the Network Connection.
#[client_conformance_test(ids = ["MQTT-4.13.2-1"])]
async fn network_connection_closed_after_server_disconnect(sut: ClientSutHandle) {
    let spec = ConnectSpec::new("close-after-disconnect").with_keep_alive(Duration::from_secs(1));
    let mut s = start(&sut, spec, false, &[]).await;
    s.result.as_ref().unwrap();
    s.conn.send(&disconnect(0x8E)).await.unwrap();
    let close = s.conn.observe_close(Duration::from_secs(4)).await;
    assert!(
        close.closed,
        "[MQTT-4.13.2-1] after a server DISCONNECT 0x8E the client left the network connection open for 4s (is_connected={})",
        still_connected(&s.client).await
    );
}

/// [MQTT-4.13.2-1] A Client that reconnects automatically closes the Network
/// Connection on a Server DISCONNECT 0x8E at once, not at its next reconnect
/// attempt.
#[client_conformance_test(ids = ["MQTT-4.13.2-1"], requires = ["client.automatic_reconnect"])]
async fn network_connection_closed_after_server_disconnect_while_reconnecting(
    sut: ClientSutHandle,
) {
    let spec = ConnectSpec::new("close-after-disconnect-reconnecting")
        .with_keep_alive(Duration::from_secs(1))
        .reconnecting_after(Duration::from_secs(1), Duration::from_secs(2));
    let mut s = start(&sut, spec, false, &[]).await;
    s.result.as_ref().unwrap();
    let sent_at = tokio::time::Instant::now();
    s.conn.send(&disconnect(0x8E)).await.unwrap();
    let close = s.conn.observe_close(Duration::from_secs(6)).await;
    let elapsed = sent_at.elapsed();
    let _ = tokio::time::timeout(Duration::from_secs(3), s.client.disconnect()).await;
    assert!(
        close.closed && elapsed < Duration::from_millis(500),
        "[MQTT-4.13.2-1] with automatic reconnect the client closed the network connection (closed={}) only after {elapsed:?}, not on the DISCONNECT",
        close.closed
    );
}
