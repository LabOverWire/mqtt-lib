#![cfg(all(feature = "broker", feature = "transport-websocket"))]

mod common;

use common::TestBroker;
use mqtt5::MqttClient;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

fn port_of(address: &str) -> u16 {
    let after_host = address
        .rsplit_once(':')
        .map(|(_, rest)| rest)
        .expect("address has a port");
    after_host
        .split('/')
        .next()
        .and_then(|port| port.parse().ok())
        .expect("address port is a number")
}

async fn silent_socket(address: &str) -> TcpStream {
    let socket = TcpStream::connect(("127.0.0.1", port_of(address)))
        .await
        .expect("silent socket connects");
    tokio::time::sleep(Duration::from_millis(200)).await;
    socket
}

async fn connects_within(client: &MqttClient, address: &str) -> bool {
    let connected = tokio::time::timeout(Duration::from_secs(5), client.connect(address)).await;
    let ok = matches!(connected, Ok(Ok(_)));
    if ok {
        client.disconnect().await.expect("client disconnects");
    }
    ok
}

#[tokio::test]
async fn a_silent_websocket_connection_does_not_block_the_next_client() {
    let broker = TestBroker::start_with_websocket().await;
    let silent = silent_socket(broker.address()).await;
    let client = MqttClient::new("after-silent-ws");
    assert!(
        connects_within(&client, broker.address()).await,
        "a WebSocket client could not connect while another connection had not sent its handshake"
    );
    drop(silent);
}

#[tokio::test]
async fn a_silent_tls_connection_does_not_block_the_next_client() {
    let broker = TestBroker::start_with_tls().await;
    let silent = silent_socket(broker.address()).await;
    let client = MqttClient::new("after-silent-tls");
    client.set_insecure_tls(true).await;
    assert!(
        connects_within(&client, broker.address()).await,
        "a TLS client could not connect while another connection had not sent its handshake"
    );
    drop(silent);
}

#[tokio::test]
async fn a_websocket_handshake_that_never_arrives_is_closed() {
    let broker = TestBroker::start_with_websocket().await;
    let mut silent = silent_socket(broker.address()).await;
    let mut byte = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(15), silent.read(&mut byte)).await;
    assert!(
        matches!(closed, Ok(Ok(0) | Err(_))),
        "the broker kept a connection that never sent its WebSocket handshake: {closed:?}"
    );
}
