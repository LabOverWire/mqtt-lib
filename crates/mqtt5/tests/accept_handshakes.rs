#![cfg(all(feature = "broker", feature = "transport-websocket"))]

mod bind_retry;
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
    let ok = matches!(connected, Ok(Ok(())));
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

#[tokio::test]
async fn a_cluster_tls_handshake_that_never_arrives_is_closed() {
    use mqtt5::broker::config::{BrokerConfig, ClusterListenerConfig, StorageConfig};
    use mqtt5::broker::MqttBroker;
    use std::net::SocketAddr;

    let _ = rustls::crypto::ring::default_provider().install_default();
    let root = common::find_workspace_root();
    let root = &root;
    let (mut broker, cluster_addr) = bind_retry::until_bound(|| async move {
        let cluster_addr: SocketAddr = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("free port");
        let config = BrokerConfig::default()
            .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"))
            .with_storage(StorageConfig::new().with_persistence(false))
            .with_cluster_listener(ClusterListenerConfig::new(vec![cluster_addr]).with_tls(
                root.join("test_certs/server.pem"),
                root.join("test_certs/server.key"),
            ));
        MqttBroker::with_config(config)
            .await
            .map(|broker| (broker, cluster_addr))
    })
    .await;
    let mut ready = broker.ready_receiver();
    let broker_task = tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&up| up).await.expect("broker ready");

    let mut silent = TcpStream::connect(cluster_addr)
        .await
        .expect("silent socket connects");
    let mut byte = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(15), silent.read(&mut byte)).await;
    broker_task.abort();
    assert!(
        matches!(closed, Ok(Ok(0) | Err(_))),
        "the cluster TLS listener kept a connection that never sent its TLS handshake: {closed:?}"
    );
}

#[tokio::test]
async fn websocket_handshakes_pending_at_shutdown_do_not_open_sessions() {
    use mqtt5::broker::config::{BrokerConfig, StorageConfig, WebSocketConfig};
    use mqtt5::broker::MqttBroker;
    use std::net::SocketAddr;
    use tokio::io::AsyncWriteExt;

    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"))
        .with_storage(StorageConfig::new().with_persistence(false))
        .with_websocket(
            WebSocketConfig::new()
                .with_bind_addresses(vec!["127.0.0.1:0".parse().expect("bind address")])
                .with_path("/mqtt".to_string()),
        );
    let mut broker = MqttBroker::with_config(config)
        .await
        .expect("broker starts");
    let ws = broker.ws_local_addr().expect("WebSocket listener bound");
    let shutdown = broker.shutdown_handle();
    let mut ready = broker.ready_receiver();
    let broker_task = tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&up| up).await.expect("broker ready");

    let mut pending = [
        TcpStream::connect(ws).await.expect("first connects"),
        TcpStream::connect(ws).await.expect("second connects"),
    ];
    for stream in &mut pending {
        stream
            .write_all(b"GET /mqtt HTTP/1.1\r\n")
            .await
            .expect("half a request line");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let asked = std::time::Instant::now();
    shutdown.shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let headers = "Host: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n";
    let mut upgraded = 0;
    for stream in &mut pending {
        if stream.write_all(headers.as_bytes()).await.is_err() {
            continue;
        }
        let mut reply = [0u8; 512];
        if let Ok(Ok(read)) =
            tokio::time::timeout(Duration::from_secs(2), stream.read(&mut reply)).await
        {
            if reply[..read].starts_with(b"HTTP/1.1 101") {
                upgraded += 1;
            }
        }
    }
    let stopped = tokio::time::timeout(Duration::from_secs(10), broker_task).await;
    assert_eq!(
        upgraded, 0,
        "{upgraded} WebSocket upgrades completed after shutdown"
    );
    assert!(stopped.is_ok(), "run() did not return after shutdown");
    assert!(
        asked.elapsed() < Duration::from_secs(4),
        "run() waited {:?} for handshakes pending at shutdown",
        asked.elapsed()
    );
}

async fn upgrades_when_accepted_alongside_shutdown() -> bool {
    use mqtt5::broker::config::{BrokerConfig, StorageConfig, WebSocketConfig};
    use mqtt5::broker::MqttBroker;
    use std::net::SocketAddr;
    use tokio::io::AsyncWriteExt;

    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"))
        .with_storage(StorageConfig::new().with_persistence(false))
        .with_websocket(
            WebSocketConfig::new()
                .with_bind_addresses(vec!["127.0.0.1:0".parse().expect("bind address")])
                .with_path("/mqtt".to_string()),
        );
    let mut broker = MqttBroker::with_config(config)
        .await
        .expect("broker starts");
    let ws = broker.ws_local_addr().expect("WebSocket listener bound");
    let shutdown = broker.shutdown_handle();
    let mut ready = broker.ready_receiver();
    let broker_task = tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&up| up).await.expect("broker ready");
    tokio::time::sleep(Duration::from_millis(50)).await;

    let blocking = std::net::TcpStream::connect(ws).expect("connects");
    tokio::task::yield_now().await;
    shutdown.shutdown();
    tokio::time::sleep(Duration::from_millis(100)).await;

    blocking.set_nonblocking(true).expect("nonblocking");
    let mut stream = TcpStream::from_std(blocking).expect("tokio stream");
    let request = "GET /mqtt HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n";
    let mut upgraded = false;
    if stream.write_all(request.as_bytes()).await.is_ok() {
        let mut reply = [0u8; 512];
        if let Ok(Ok(read)) =
            tokio::time::timeout(Duration::from_secs(1), stream.read(&mut reply)).await
        {
            upgraded = reply[..read].starts_with(b"HTTP/1.1 101");
        }
    }
    drop(stream);
    let stopped = tokio::time::timeout(Duration::from_secs(10), broker_task).await;
    assert!(stopped.is_ok(), "run() did not return after shutdown");
    upgraded
}

#[tokio::test]
async fn a_connection_accepted_alongside_shutdown_does_not_open_a_session() {
    let trials = 20;
    let mut upgraded = 0;
    for _ in 0..trials {
        if upgrades_when_accepted_alongside_shutdown().await {
            upgraded += 1;
        }
    }
    assert_eq!(
        upgraded, 0,
        "{upgraded}/{trials} connections accepted alongside shutdown completed the WebSocket upgrade"
    );
}
