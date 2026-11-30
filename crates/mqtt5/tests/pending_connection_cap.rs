#![cfg(all(
    feature = "broker",
    feature = "transport-websocket",
    feature = "transport-quic"
))]

mod common;

use mqtt5::broker::config::{BrokerConfig, QuicConfig, StorageConfig, TlsConfig, WebSocketConfig};
use mqtt5::broker::MqttBroker;
use mqtt5::MqttClient;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

struct Listeners {
    tcp: SocketAddr,
    tls: SocketAddr,
    ws: SocketAddr,
    quic: SocketAddr,
    broker: JoinHandle<()>,
}

impl Drop for Listeners {
    fn drop(&mut self) {
        self.broker.abort();
    }
}

async fn start(config: BrokerConfig) -> Listeners {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let root = common::find_workspace_root();
    let cert = root.join("test_certs/server.pem");
    let key = root.join("test_certs/server.key");
    let any_port: SocketAddr = "127.0.0.1:0".parse().expect("bind address");
    let config = config
        .with_bind_address(any_port)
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

fn pending_cap(max_pending: usize) -> BrokerConfig {
    BrokerConfig::default().with_max_pending_connections(max_pending)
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

async fn still_open(socket: &mut TcpStream) -> bool {
    let mut byte = [0u8; 1];
    tokio::time::timeout(Duration::from_millis(500), socket.read(&mut byte))
        .await
        .is_err()
}

async fn connects(client_id: &str, url: &str) -> Option<MqttClient> {
    let client = MqttClient::new(client_id);
    client.set_insecure_tls(true).await;
    let connected = tokio::time::timeout(Duration::from_secs(20), client.connect(url)).await;
    matches!(connected, Ok(Ok(()))).then_some(client)
}

fn connecting(client_id: &str, url: String) -> JoinHandle<Option<MqttClient>> {
    let client_id = client_id.to_string();
    tokio::spawn(async move { connects(&client_id, &url).await })
}

async fn still_connecting(attempt: &mut JoinHandle<Option<MqttClient>>) -> bool {
    tokio::time::timeout(Duration::from_secs(1), attempt)
        .await
        .is_err()
}

async fn connected_within(attempt: JoinHandle<Option<MqttClient>>, wait: Duration) -> bool {
    match tokio::time::timeout(wait, attempt).await {
        Ok(Ok(Some(client))) => {
            client.disconnect().await.expect("client disconnects");
            true
        }
        _ => false,
    }
}

#[tokio::test]
async fn a_tcp_client_over_the_pending_cap_waits_until_a_slot_frees() {
    let listeners = start(pending_cap(2)).await;
    let mut first = silent(listeners.tcp).await;
    let mut second = silent(listeners.tcp).await;
    let mut waiting = connecting("pending-cap-tcp", format!("mqtt://{}", listeners.tcp));

    assert!(
        still_connecting(&mut waiting).await,
        "a third TCP client finished connecting while two silent connections held the pending cap of 2"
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
        connected_within(waiting, Duration::from_secs(5)).await,
        "the waiting TCP client did not connect after a silent connection closed"
    );
    drop(second);
}

#[tokio::test]
async fn the_pending_cap_is_shared_across_listeners() {
    let listeners = start(pending_cap(2)).await;
    let mut tcp = silent(listeners.tcp).await;
    let ws = silent(listeners.ws).await;
    let mut over_tls = connecting("pending-cap-tls", format!("mqtts://{}", listeners.tls));
    let mut over_ws = connecting("pending-cap-ws", format!("ws://{}/mqtt", listeners.ws));
    let mut over_quic = connecting("pending-cap-quic", format!("quic://{}", listeners.quic));

    assert!(
        still_connecting(&mut over_tls).await,
        "a TLS client finished connecting while a TCP and a WebSocket connection held the pending cap of 2"
    );
    assert!(
        still_connecting(&mut over_ws).await,
        "a WebSocket client finished connecting while a TCP and a WebSocket connection held the pending cap of 2"
    );
    assert!(
        still_connecting(&mut over_quic).await,
        "a QUIC client finished connecting while a TCP and a WebSocket connection held the pending cap of 2"
    );

    drop(ws);
    assert!(
        connected_within(over_tls, Duration::from_secs(10)).await,
        "the waiting TLS client did not connect after the silent WebSocket connection closed"
    );
    assert!(
        connected_within(over_ws, Duration::from_secs(10)).await,
        "the waiting WebSocket client did not connect after the silent WebSocket connection closed"
    );
    assert!(
        connected_within(over_quic, Duration::from_secs(10)).await,
        "the waiting QUIC client did not connect after the silent WebSocket connection closed"
    );
    assert!(
        still_open(&mut tcp).await,
        "the silent TCP connection was closed"
    );
}

#[tokio::test]
async fn a_connection_that_completed_connect_leaves_the_pending_count() {
    let listeners = start(pending_cap(1)).await;
    let url = format!("mqtt://{}", listeners.tcp);
    let first = connects("pending-cap-first", &url)
        .await
        .expect("a client connects under the cap");
    let second = connects("pending-cap-second", &url)
        .await
        .expect("a second client connects although the first one holds no pending slot");
    let stalled = silent(listeners.tcp).await;
    let mut waiting = connecting("pending-cap-third", url);

    assert!(
        still_connecting(&mut waiting).await,
        "a client finished connecting while a silent connection held the pending cap of 1"
    );
    drop(stalled);
    assert!(
        connected_within(waiting, Duration::from_secs(5)).await,
        "the waiting client did not connect after the silent connection closed"
    );
    first.disconnect().await.expect("client disconnects");
    second.disconnect().await.expect("client disconnects");
}

#[tokio::test]
async fn a_handshake_timeout_leaves_the_pending_count() {
    let listeners = start(pending_cap(1)).await;
    let mut stalled = silent(listeners.tls).await;
    let mut waiting = connecting("pending-cap-tls", format!("mqtts://{}", listeners.tls));

    assert!(
        still_connecting(&mut waiting).await,
        "a TLS client finished connecting while a stalled TLS handshake held the pending cap of 1"
    );
    assert!(
        closed_within(&mut stalled, Duration::from_secs(15)).await,
        "the broker kept a TLS connection that never sent its handshake"
    );
    assert!(
        connected_within(waiting, Duration::from_secs(5)).await,
        "the waiting TLS client did not connect after the stalled handshake timed out"
    );
}

#[tokio::test]
async fn a_burst_of_clients_within_max_clients_all_connect() {
    let listeners = start(BrokerConfig::default().with_max_clients(8)).await;
    let attempts: Vec<_> = (0..8)
        .map(|i| {
            connecting(
                &format!("pending-cap-burst-{i}"),
                format!("mqtts://{}", listeners.tls),
            )
        })
        .collect();
    let mut connected = 0;
    for attempt in attempts {
        if connected_within(attempt, Duration::from_secs(20)).await {
            connected += 1;
        }
    }
    assert_eq!(
        connected, 8,
        "only {connected} of 8 simultaneous TLS clients connected with max_clients 8 and the default pending cap of 2"
    );
}

fn quic_peer(stream_window: Option<u32>) -> quinn::Endpoint {
    let root = common::find_workspace_root();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(root.join("test_certs/ca.pem")).expect("ca pem"))
        .expect("ca added");
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"mqtt".to_vec()];
    let mut client_config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).expect("quic tls"),
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(1)));
    if let Some(window) = stream_window {
        transport.stream_receive_window(quinn::VarInt::from_u32(window));
    }
    client_config.transport_config(Arc::new(transport));
    let mut endpoint =
        quinn::Endpoint::client("127.0.0.1:0".parse().expect("addr")).expect("client endpoint");
    endpoint.set_default_client_config(client_config);
    endpoint
}

#[tokio::test]
async fn a_quic_peer_that_opens_no_control_stream_is_closed_after_the_handshake_timeout() {
    let listeners = start(pending_cap(1)).await;
    let endpoint = quic_peer(None);
    let idle = endpoint
        .connect(listeners.quic, "localhost")
        .expect("connect starts")
        .await
        .expect("QUIC handshake completes");
    let mut waiting = connecting(
        "pending-cap-after-quic",
        format!("mqtt://{}", listeners.tcp),
    );

    assert!(
        tokio::time::timeout(Duration::from_secs(5), &mut waiting)
            .await
            .is_err(),
        "a TCP client finished connecting while a QUIC peer held the pending cap of 1"
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(15), idle.closed())
            .await
            .is_ok(),
        "the broker kept a QUIC connection that opened no control stream for 20 s"
    );
    assert!(
        connected_within(waiting, Duration::from_secs(5)).await,
        "the waiting TCP client did not connect after the QUIC peer was closed"
    );
}

#[tokio::test]
async fn a_quic_peer_that_never_reads_its_connack_leaves_the_pending_count() {
    let listeners = start(pending_cap(1)).await;
    let endpoint = quic_peer(Some(0));
    let blocked = endpoint
        .connect(listeners.quic, "localhost")
        .expect("connect starts")
        .await
        .expect("QUIC handshake completes");
    let (mut control, mut replies) = blocked.open_bi().await.expect("control stream opens");
    control
        .write_all(&[
            0x10, 14, 0, 4, b'M', b'Q', b'T', b'T', 5, 0x02, 0, 0, 0, 0, 1, b'q',
        ])
        .await
        .expect("CONNECT written");
    let mut connack = [0u8; 16];
    assert!(
        tokio::time::timeout(Duration::from_secs(1), replies.read(&mut connack))
            .await
            .is_err(),
        "the QUIC peer with a zero receive window read its CONNACK"
    );
    assert!(
        connected_within(
            connecting(
                "pending-cap-after-blocked-quic",
                format!("mqtt://{}", listeners.tcp)
            ),
            Duration::from_secs(5)
        )
        .await,
        "a QUIC peer that never let the broker write its CONNACK kept the pending cap of 1"
    );
}

async fn forward_one_initial(broker_quic: SocketAddr) -> (quinn::Endpoint, JoinHandle<bool>) {
    let front = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("front socket");
    let back = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("back socket");
    let endpoint = quic_peer(None);
    let handshake = endpoint
        .connect(front.local_addr().expect("front address"), "localhost")
        .expect("connect starts");
    let initiating = tokio::spawn(async move { handshake.await.is_ok() });
    let mut datagram = [0u8; 2048];
    let (len, _) = front.recv_from(&mut datagram).await.expect("Initial");
    back.send_to(&datagram[..len], broker_quic)
        .await
        .expect("Initial forwarded");
    (endpoint, initiating)
}

#[tokio::test]
async fn unanswered_quic_initials_hold_at_most_half_the_pending_slots() {
    let listeners = start(pending_cap(2)).await;
    let first = forward_one_initial(listeners.quic).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second = forward_one_initial(listeners.quic).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(
        connected_within(
            connecting(
                "pending-cap-after-initials",
                format!("mqtt://{}", listeners.tcp)
            ),
            Duration::from_secs(3)
        )
        .await,
        "two QUIC Initials whose senders never answered held both slots of the pending cap of 2"
    );
    first.1.abort();
    second.1.abort();
}

#[tokio::test]
async fn an_unanswered_quic_initial_does_not_take_a_pending_cap_of_one() {
    let listeners = start(pending_cap(1)).await;
    let initial = forward_one_initial(listeners.quic).await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(
        connected_within(
            connecting(
                "pending-cap-one-after-initial",
                format!("mqtt://{}", listeners.tcp)
            ),
            Duration::from_secs(3)
        )
        .await,
        "a QUIC Initial whose sender never answered held the pending cap of 1"
    );
    initial.1.abort();
}

#[tokio::test]
async fn unanswered_quic_initials_hold_less_than_half_of_an_odd_pending_cap() {
    let listeners = start(pending_cap(3)).await;
    let first = forward_one_initial(listeners.quic).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let second = forward_one_initial(listeners.quic).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let silent_socket = silent(listeners.tcp).await;

    assert!(
        connected_within(
            connecting(
                "pending-cap-three-after-initials",
                format!("mqtt://{}", listeners.tcp)
            ),
            Duration::from_secs(3)
        )
        .await,
        "two QUIC Initials whose senders never answered and one silent socket held the pending cap of 3"
    );
    drop(silent_socket);
    first.1.abort();
    second.1.abort();
}
