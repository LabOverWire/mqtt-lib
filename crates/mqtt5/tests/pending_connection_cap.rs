#![cfg(all(
    feature = "broker",
    feature = "transport-websocket",
    feature = "transport-quic"
))]

mod common;

use mqtt5::broker::config::{BrokerConfig, QuicConfig, StorageConfig, TlsConfig, WebSocketConfig};
use mqtt5::broker::MqttBroker;
use mqtt5::MqttClient;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;

struct Listeners {
    tcp: SocketAddr,
    tls: SocketAddr,
    ws: SocketAddr,
    quic: SocketAddr,
    broker: tokio::task::JoinHandle<()>,
}

impl Drop for Listeners {
    fn drop(&mut self) {
        self.broker.abort();
    }
}

async fn start(max_pending: usize) -> Listeners {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let root = common::find_workspace_root();
    let cert = root.join("test_certs/server.pem");
    let key = root.join("test_certs/server.key");
    let any_port: SocketAddr = "127.0.0.1:0".parse().expect("bind address");
    let config = BrokerConfig::default()
        .with_bind_address(any_port)
        .with_max_pending_connections(max_pending)
        .with_storage(StorageConfig::new().with_persistence(false))
        .with_tls(
            TlsConfig::new(cert.clone(), key.clone())
                .with_require_client_cert(false)
                .with_bind_address(any_port),
        )
        .with_websocket(
            WebSocketConfig::new()
                .with_bind_addresses(vec![any_port])
                .with_path("/mqtt".to_string()),
        )
        .with_quic(QuicConfig::new(cert, key).with_bind_address(any_port));
    let mut broker = MqttBroker::with_config(config)
        .await
        .expect("broker starts");
    let tcp = broker.local_addr().expect("TCP listener bound");
    let tls = broker.tls_local_addr().expect("TLS listener bound");
    let ws = broker.ws_local_addr().expect("WebSocket listener bound");
    let quic = broker.quic_local_addr().expect("QUIC endpoint bound");
    let mut ready = broker.ready_receiver();
    let task = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&up| up).await.expect("broker ready");
    Listeners {
        tcp,
        tls,
        ws,
        quic,
        broker: task,
    }
}

async fn silent(addr: SocketAddr) -> TcpStream {
    let socket = TcpStream::connect(addr).await.expect("socket connects");
    tokio::time::sleep(Duration::from_millis(200)).await;
    socket
}

async fn closed_within(socket: &mut TcpStream, wait: Duration) -> bool {
    let mut byte = [0u8; 1];
    matches!(
        tokio::time::timeout(wait, socket.read(&mut byte)).await,
        Ok(Ok(0) | Err(_))
    )
}

async fn closed_at_once(socket: &mut TcpStream) -> bool {
    closed_within(socket, Duration::from_secs(1)).await
}

async fn still_open(socket: &mut TcpStream) -> bool {
    let mut byte = [0u8; 1];
    tokio::time::timeout(Duration::from_millis(500), socket.read(&mut byte))
        .await
        .is_err()
}

async fn connects(client_id: &str, url: &str) -> Option<MqttClient> {
    let client = MqttClient::new(client_id);
    client.set_insecure_tls(true).await;
    let connected = tokio::time::timeout(Duration::from_secs(5), client.connect(url)).await;
    matches!(connected, Ok(Ok(()))).then_some(client)
}

async fn connects_after_release(client_id: &str, url: &str) -> bool {
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Some(client) = connects(client_id, url).await {
            client.disconnect().await.expect("client disconnects");
            return true;
        }
    }
    false
}

#[tokio::test]
async fn tcp_connections_over_the_pending_cap_are_closed_until_one_leaves() {
    let listeners = start(2).await;
    let mut first = silent(listeners.tcp).await;
    let mut second = silent(listeners.tcp).await;
    let mut over = silent(listeners.tcp).await;

    assert!(
        closed_at_once(&mut over).await,
        "a third silent TCP connection was kept with a pending cap of 2"
    );
    assert!(
        still_open(&mut first).await,
        "the first silent connection was closed"
    );
    assert!(
        still_open(&mut second).await,
        "the second silent connection was closed"
    );

    drop(first);
    assert!(
        connects_after_release("pending-cap-tcp", &format!("mqtt://{}", listeners.tcp)).await,
        "no client could connect after a silent connection closed"
    );
    drop(second);
}

#[tokio::test]
async fn the_pending_cap_is_shared_across_listeners() {
    let listeners = start(2).await;
    let mut tcp = silent(listeners.tcp).await;
    let ws = silent(listeners.ws).await;
    let mut over_tls = silent(listeners.tls).await;
    let mut over_ws = silent(listeners.ws).await;

    assert!(
        closed_at_once(&mut over_tls).await,
        "a TLS connection was kept while a TCP and a WebSocket connection held the pending cap of 2"
    );
    assert!(
        closed_at_once(&mut over_ws).await,
        "a WebSocket connection was kept while a TCP and a WebSocket connection held the pending cap of 2"
    );
    assert!(
        connects("pending-cap-quic", &format!("quic://{}", listeners.quic))
            .await
            .is_none(),
        "a QUIC client connected while the pending cap was full"
    );
    assert!(
        still_open(&mut tcp).await,
        "the silent TCP connection was closed"
    );

    drop(ws);
    assert!(
        connects_after_release("pending-cap-ws", &format!("ws://{}/mqtt", listeners.ws)).await,
        "no WebSocket client could connect after the silent WebSocket connection closed"
    );
    drop(tcp);
    assert!(
        connects_after_release(
            "pending-cap-quic-after",
            &format!("quic://{}", listeners.quic)
        )
        .await,
        "no QUIC client could connect after the silent TCP connection closed"
    );
}

#[tokio::test]
async fn a_connection_that_completed_connect_leaves_the_pending_count() {
    let listeners = start(1).await;
    let connected = connects(
        "pending-cap-connected",
        &format!("mqtt://{}", listeners.tcp),
    )
    .await
    .expect("a client connects under the cap");
    let mut waiting = silent(listeners.tcp).await;
    let mut over = silent(listeners.tcp).await;

    assert!(
        still_open(&mut waiting).await,
        "a silent connection was closed although the only other connection had completed CONNECT"
    );
    assert!(
        closed_at_once(&mut over).await,
        "a second silent connection was kept with a pending cap of 1"
    );
    connected.disconnect().await.expect("client disconnects");
}

#[tokio::test]
async fn a_handshake_timeout_leaves_the_pending_count() {
    let listeners = start(1).await;
    let mut stalled = silent(listeners.tls).await;
    let mut over = silent(listeners.tls).await;

    assert!(
        closed_at_once(&mut over).await,
        "a second TLS connection was kept while one TLS handshake held the pending cap of 1"
    );
    assert!(
        closed_within(&mut stalled, Duration::from_secs(15)).await,
        "the broker kept a TLS connection that never sent its handshake"
    );
    assert!(
        connects_after_release("pending-cap-tls", &format!("mqtts://{}", listeners.tls)).await,
        "no TLS client could connect after a handshake timed out"
    );
}
