#![cfg(all(feature = "broker", feature = "transport-websocket"))]

mod common;

use mqtt5::broker::config::{BrokerConfig, StorageConfig, TlsConfig, WebSocketConfig};
use mqtt5::broker::MqttBroker;
use mqtt5::{MqttClient, QoS};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

const HEALTH_GET: &[u8] =
    b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nUser-Agent: ELB-HealthChecker/2.0\r\n\r\n";
const HEALTH_HEAD: &[u8] = b"HEAD /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";
const HEALTH_RESPONSE: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n";
const UPGRADE_HEADERS: &str = "Host: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: mqtt\r\n";

struct Running {
    ws: SocketAddr,
    wss: SocketAddr,
    broker: JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.broker.abort();
    }
}

async fn start(health_path: Option<&str>, max_pending: Option<usize>) -> Running {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let root = common::find_workspace_root();
    let any_port: SocketAddr = "127.0.0.1:0".parse().expect("bind address");
    let ws = WebSocketConfig::new().with_bind_address(any_port);
    let wss = WebSocketConfig::new()
        .with_bind_address(any_port)
        .with_tls(true);
    let (ws, wss) = match health_path {
        Some(path) => (ws.with_health_path(path), wss.with_health_path(path)),
        None => (ws, wss),
    };
    let config = BrokerConfig::default()
        .with_bind_address(any_port)
        .with_storage(StorageConfig::new().with_persistence(false))
        .with_tls(
            TlsConfig::new(
                root.join("test_certs/server.pem"),
                root.join("test_certs/server.key"),
            )
            .with_bind_address(any_port),
        )
        .with_websocket(ws)
        .with_websocket_tls(wss);
    let config = match max_pending {
        Some(max) => config.with_max_pending_connections(max),
        None => config,
    };
    let mut broker = MqttBroker::with_config(config)
        .await
        .expect("broker starts");
    let ws = broker.ws_local_addr().expect("WebSocket listener bound");
    let wss = broker.ws_tls_local_addr().expect("WSS listener bound");
    let mut ready = broker.ready_receiver();
    let broker = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&up| up).await.expect("broker ready");
    Running { ws, wss, broker }
}

async fn tls_stream(addr: SocketAddr) -> tokio_rustls::client::TlsStream<TcpStream> {
    let root = common::find_workspace_root();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file(root.join("test_certs/ca.pem")).expect("ca pem"))
        .expect("ca added");
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls));
    let tcp = TcpStream::connect(addr).await.expect("socket connects");
    connector
        .connect(ServerName::try_from("localhost").expect("server name"), tcp)
        .await
        .expect("TLS handshake completes")
}

struct Reply {
    bytes: Vec<u8>,
    closed: bool,
}

impl Reply {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

async fn exchange<S>(mut stream: S, request: &[u8]) -> Reply
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream.write_all(request).await.expect("request sent");
    read_reply(&mut stream).await
}

async fn read_reply<S>(stream: &mut S) -> Reply
where
    S: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let finished =
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut bytes)).await;
    Reply {
        bytes,
        closed: matches!(finished, Ok(Ok(_) | Err(_))),
    }
}

async fn plain(addr: SocketAddr) -> TcpStream {
    TcpStream::connect(addr).await.expect("socket connects")
}

#[tokio::test]
async fn get_on_the_health_path_is_answered_with_ok_and_closed() {
    let broker = start(Some("/health"), None).await;
    let reply = exchange(plain(broker.ws).await, HEALTH_GET).await;
    assert_eq!(reply.text(), format!("{HEALTH_RESPONSE}OK"));
    assert!(
        reply.closed,
        "the connection stayed open after the health response"
    );
}

#[tokio::test]
async fn head_on_the_health_path_is_answered_without_a_body() {
    let broker = start(Some("/health"), None).await;
    let reply = exchange(plain(broker.ws).await, HEALTH_HEAD).await;
    assert_eq!(reply.text(), HEALTH_RESPONSE);
    assert!(
        reply.closed,
        "the connection stayed open after the health response"
    );
}

#[tokio::test]
async fn health_query_string_is_ignored_when_matching_the_path() {
    let broker = start(Some("/health"), None).await;
    let reply = exchange(
        plain(broker.ws).await,
        b"GET /health?probe=1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert_eq!(reply.text(), format!("{HEALTH_RESPONSE}OK"));
}

#[tokio::test]
async fn get_and_head_on_the_health_path_are_answered_over_wss() {
    let broker = start(Some("/health"), None).await;
    let get = exchange(tls_stream(broker.wss).await, HEALTH_GET).await;
    assert_eq!(get.text(), format!("{HEALTH_RESPONSE}OK"));
    assert!(
        get.closed,
        "the WSS connection stayed open after the health response"
    );
    let head = exchange(tls_stream(broker.wss).await, HEALTH_HEAD).await;
    assert_eq!(head.text(), HEALTH_RESPONSE);
    assert!(
        head.closed,
        "the WSS connection stayed open after the health response"
    );
}

#[tokio::test]
async fn mqtt_clients_still_connect_and_publish_with_a_health_path_set() {
    let broker = start(Some("/health"), None).await;
    for (client_id, url) in [
        ("health-ws", format!("ws://{}/mqtt", broker.ws)),
        ("health-wss", format!("wss://{}/mqtt", broker.wss)),
    ] {
        let client = MqttClient::new(client_id);
        client.set_insecure_tls(true).await;
        tokio::time::timeout(Duration::from_secs(10), client.connect(&url))
            .await
            .expect("connect finished in time")
            .expect("client connects");
        let (received_tx, mut received_rx) = tokio::sync::mpsc::unbounded_channel();
        client
            .subscribe(&format!("health/{client_id}"), move |message| {
                let _ = received_tx.send(message.payload.clone());
            })
            .await
            .expect("subscribe succeeds");
        client
            .publish_qos(
                &format!("health/{client_id}"),
                b"alive".to_vec(),
                QoS::AtLeastOnce,
            )
            .await
            .expect("publish succeeds");
        let payload = tokio::time::timeout(Duration::from_secs(5), received_rx.recv())
            .await
            .expect("message delivered in time")
            .expect("message delivered");
        assert_eq!(payload, b"alive");
        client.disconnect().await.expect("client disconnects");
    }
}

#[tokio::test]
async fn without_a_health_path_get_on_health_gets_no_response() {
    let broker = start(None, None).await;
    let reply = exchange(plain(broker.ws).await, HEALTH_GET).await;
    assert!(
        reply.bytes.is_empty(),
        "unexpected response without a health path: {:?}",
        reply.text()
    );
    assert!(reply.closed, "the connection stayed open");
}

#[tokio::test]
async fn other_paths_and_methods_keep_the_websocket_handshake_behaviour() {
    let broker = start(Some("/health"), None).await;

    let other_path = exchange(
        plain(broker.ws).await,
        b"GET /other HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert!(
        other_path.bytes.is_empty(),
        "GET /other without an upgrade got {:?}",
        other_path.text()
    );
    assert!(other_path.closed, "the connection stayed open");

    let post = exchange(
        plain(broker.ws).await,
        b"POST /health HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    assert!(post.bytes.is_empty(), "POST /health got {:?}", post.text());

    let upgrade_other = exchange(
        plain(broker.ws).await,
        format!("GET /other HTTP/1.1\r\n{UPGRADE_HEADERS}\r\n").as_bytes(),
    )
    .await;
    assert!(
        upgrade_other.text().starts_with("HTTP/1.1 404"),
        "an upgrade on another path got {:?}",
        upgrade_other.text()
    );

    let upgrade_health = exchange(
        plain(broker.ws).await,
        format!("GET /health HTTP/1.1\r\n{UPGRADE_HEADERS}\r\n").as_bytes(),
    )
    .await;
    assert!(
        upgrade_health.text().starts_with("HTTP/1.1 404"),
        "an upgrade on the health path got {:?}",
        upgrade_health.text()
    );

    let mut upgrade_mqtt = plain(broker.ws).await;
    upgrade_mqtt
        .write_all(format!("GET /mqtt HTTP/1.1\r\n{UPGRADE_HEADERS}\r\n").as_bytes())
        .await
        .expect("request sent");
    let mut head = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(5), upgrade_mqtt.read_exact(&mut head))
        .await
        .expect("upgrade answered in time")
        .expect("upgrade answered");
    assert_eq!(&head, b"HTTP/1.1 101");
}

#[tokio::test]
async fn a_health_request_holds_and_then_releases_the_pending_connection_slot() {
    let broker = start(Some("/health"), Some(1)).await;
    let mut health = plain(broker.ws).await;
    health
        .write_all(b"GET /health HTTP/1.1\r\n")
        .await
        .expect("partial request sent");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let url = format!("ws://{}/mqtt", broker.ws);
    let mut waiting = tokio::spawn(async move {
        let client = MqttClient::new("after-health");
        let connected = tokio::time::timeout(Duration::from_secs(20), client.connect(&url)).await;
        matches!(connected, Ok(Ok(()))).then_some(client)
    });
    assert!(
        tokio::time::timeout(Duration::from_secs(1), &mut waiting)
            .await
            .is_err(),
        "a client connected while an unfinished health request held the only pending slot"
    );

    health
        .write_all(b"Host: 127.0.0.1\r\n\r\n")
        .await
        .expect("rest of the request sent");
    let reply = read_reply(&mut health).await;
    assert_eq!(reply.text(), format!("{HEALTH_RESPONSE}OK"));
    assert!(
        reply.closed,
        "the connection stayed open after the health response"
    );

    let client = tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("client finished connecting in time")
        .expect("client task completed")
        .expect("client connected after the health request released the pending slot");
    client.disconnect().await.expect("client disconnects");
}

#[tokio::test]
async fn bare_lf_and_absolute_form_requests_are_handled_with_a_health_path_set() {
    let broker = start(Some("/health"), None).await;

    let lf_upgrade = exchange(
        plain(broker.ws).await,
        format!(
            "GET /mqtt HTTP/1.1\n{}\n",
            UPGRADE_HEADERS.replace("\r\n", "\n")
        )
        .as_bytes(),
    )
    .await;
    assert!(
        lf_upgrade.text().starts_with("HTTP/1.1 101"),
        "a bare-LF upgrade got {:?}",
        lf_upgrade.text()
    );

    let lf_health = exchange(
        plain(broker.ws).await,
        b"GET /health HTTP/1.1\nHost: 127.0.0.1\n\n",
    )
    .await;
    assert!(
        lf_health.text().starts_with("HTTP/1.1 200 OK"),
        "a bare-LF health check got {:?}",
        lf_health.text()
    );

    let absolute = exchange(
        plain(broker.ws).await,
        b"GET http://127.0.0.1/health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert!(
        absolute.text().starts_with("HTTP/1.1 200 OK"),
        "an absolute-form health check got {:?}",
        absolute.text()
    );
}
