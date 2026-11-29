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
    let mut broker = MqttBroker::with_config(config)
        .await
        .expect("broker starts");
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
