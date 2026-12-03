#![cfg(feature = "broker")]
#![cfg(feature = "transport-quic")]

use mqtt5::broker::config::{
    BrokerConfig, QuicConfig as BrokerQuicConfig, StorageBackend, StorageConfig,
};
use mqtt5::broker::MqttBroker;
use mqtt5::transport::StreamStrategy;
use mqtt5::MqttClient;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ulid::Ulid;

const LARGE_PAYLOAD: usize = 6 << 20;
const DEFAULT_MAX_PACKET_SIZE: usize = 256 << 20;
const DEADLINE: Duration = Duration::from_secs(30);
const WINDOW_BEFORE_CONNECT: u64 = 1 << 20;
const BROKER_STREAM_LIMIT: usize = 100;
const BROKER_STREAM_WINDOW: usize = 256 << 10;
const RELOADED_KEEP_ALIVE: Duration = Duration::from_secs(1234);

fn broker_config(max_packet_size: usize, quic_config: BrokerQuicConfig) -> BrokerConfig {
    BrokerConfig::default()
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory))
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_max_packet_size(max_packet_size)
        .with_quic(quic_config)
}

fn quic_listener() -> BrokerQuicConfig {
    BrokerQuicConfig::new(
        PathBuf::from("../../test_certs/server.pem"),
        PathBuf::from("../../test_certs/server.key"),
    )
    .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
}

async fn start_broker(max_packet_size: usize) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = broker_config(max_packet_size, quic_listener());
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let quic_addr = broker
        .quic_local_addr()
        .expect("QUIC endpoint must be bound");
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    (quic_addr, handle)
}

async fn connect_client(addr: SocketAddr, strategy: StreamStrategy) -> Arc<MqttClient> {
    let client = Arc::new(MqttClient::new(format!("budget-{}", Ulid::new())));
    client.set_insecure_tls(true).await;
    client.set_quic_stream_strategy(strategy).await;
    client.connect(&format!("quic://{addr}")).await.unwrap();
    client
}

async fn completed_publishes(
    client: &Arc<MqttClient>,
    publishes: usize,
    payload_bytes: usize,
) -> Result<usize, tokio::time::error::Elapsed> {
    let tasks: Vec<_> = (0..publishes)
        .map(|index| {
            let client = Arc::clone(client);
            tokio::spawn(async move {
                client
                    .publish_qos0(format!("budget/{index}"), vec![3u8; payload_bytes])
                    .await
            })
        })
        .collect();

    tokio::time::timeout(DEADLINE, async {
        let mut completed = 0;
        for task in tasks {
            if matches!(task.await, Ok(Ok(_))) {
                completed += 1;
            }
        }
        completed
    })
    .await
}

async fn concurrent_large_publishes(
    strategy: StreamStrategy,
    publishes: usize,
    payload_bytes: usize,
    max_packet_size: usize,
) {
    let (addr, broker) = start_broker(max_packet_size).await;
    let client = connect_client(addr, strategy).await;
    let completed = completed_publishes(&client, publishes, payload_bytes).await;

    broker.abort();
    assert_eq!(
        completed,
        Ok(publishes),
        "concurrent large publishes stalled"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_forty_concurrent_large_publishes_per_publish_complete() {
    concurrent_large_publishes(
        StreamStrategy::DataPerPublish,
        40,
        LARGE_PAYLOAD,
        DEFAULT_MAX_PACKET_SIZE,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_concurrent_large_publishes_per_publish_complete() {
    concurrent_large_publishes(
        StreamStrategy::DataPerPublish,
        50,
        LARGE_PAYLOAD,
        DEFAULT_MAX_PACKET_SIZE,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hundred_concurrent_large_publishes_per_topic_complete() {
    concurrent_large_publishes(
        StreamStrategy::DataPerTopic,
        100,
        LARGE_PAYLOAD,
        DEFAULT_MAX_PACKET_SIZE,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_stream_waiting_behind_a_one_frame_budget_completes() {
    concurrent_large_publishes(StreamStrategy::DataPerPublish, 120, 600 << 10, 1 << 20).await;
}

async fn connect_after_reload(addr: SocketAddr) -> Arc<MqttClient> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let client = connect_client(addr, StreamStrategy::DataPerPublish).await;
        if client.keep_alive().await == RELOADED_KEEP_ALIVE {
            return client;
        }
        client.disconnect().await.unwrap();
        assert!(
            tokio::time::Instant::now() < deadline,
            "the reloaded config never reached new connections"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_large_publishes_complete_after_a_reload_lowers_the_quic_stream_limit() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let initial = broker_config(DEFAULT_MAX_PACKET_SIZE, quic_listener());
    std::fs::write(&path, serde_json::to_string(&initial).unwrap()).unwrap();
    let mut broker = MqttBroker::with_config_file(initial, path.clone())
        .await
        .unwrap();
    let addr = broker.quic_local_addr().unwrap();
    let reload = broker.manual_reload_sender().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });

    let mut reloaded = broker_config(
        DEFAULT_MAX_PACKET_SIZE,
        quic_listener().with_max_concurrent_streams(1),
    );
    reloaded.server_keep_alive = Some(RELOADED_KEEP_ALIVE);
    std::fs::write(&path, serde_json::to_string(&reloaded).unwrap()).unwrap();
    reload.send(()).await.unwrap();

    let client = connect_after_reload(addr).await;
    let completed = completed_publishes(&client, 50, LARGE_PAYLOAD).await;

    handle.abort();
    assert_eq!(
        completed,
        Ok(50),
        "large publishes stalled after the reload"
    );
}

fn raw_quic_endpoint() -> quinn::Endpoint {
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(CertificateDer::from_pem_file("../../test_certs/ca.pem").unwrap())
        .unwrap();
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"mqtt".to_vec()];
    let mut client_config = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap(),
    ));
    let mut transport = quinn::TransportConfig::default();
    transport.send_window(64 << 20);
    client_config.transport_config(Arc::new(transport));
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(client_config);
    endpoint
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn streams_opened_before_connect_share_only_the_initial_connection_window() {
    let (addr, broker) = start_broker(DEFAULT_MAX_PACKET_SIZE).await;
    let endpoint = raw_quic_endpoint();
    let connection = endpoint.connect(addr, "localhost").unwrap().await.unwrap();
    let (mut control, _replies) = connection.open_bi().await.unwrap();
    control.write_all(&[0x10]).await.unwrap();

    let accepted = Arc::new(AtomicU64::new(0));
    let chunk = vec![7u8; BROKER_STREAM_WINDOW];
    let mut writers = Vec::new();
    for _ in 0..BROKER_STREAM_LIMIT {
        let mut stream = connection.open_uni().await.unwrap();
        let accepted = Arc::clone(&accepted);
        let chunk = chunk.clone();
        writers.push(tokio::spawn(async move {
            while let Ok(written) = stream.write(&chunk).await {
                accepted.fetch_add(written as u64, Ordering::SeqCst);
            }
        }));
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let accepted = accepted.load(Ordering::SeqCst);

    for writer in writers {
        writer.abort();
    }
    connection.close(0u32.into(), b"done");
    broker.abort();
    assert!(
        accepted >= WINDOW_BEFORE_CONNECT / 2,
        "the broker granted only {accepted} bytes of stream data before CONNECT"
    );
    assert!(
        accepted <= WINDOW_BEFORE_CONNECT,
        "the broker granted {accepted} bytes of stream data before CONNECT, more than the {WINDOW_BEFORE_CONNECT} byte window"
    );
}
