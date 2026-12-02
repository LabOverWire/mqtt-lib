#![cfg(feature = "broker")]
#![cfg(feature = "transport-quic")]

use mqtt5::broker::config::{
    BrokerConfig, QuicConfig as BrokerQuicConfig, StorageBackend, StorageConfig,
};
use mqtt5::broker::MqttBroker;
use mqtt5::transport::StreamStrategy;
use mqtt5::MqttClient;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use ulid::Ulid;

const LARGE_PAYLOAD: usize = 6 << 20;
const DEFAULT_MAX_PACKET_SIZE: usize = 256 << 20;
const DEADLINE: Duration = Duration::from_secs(30);

async fn start_broker(max_packet_size: usize) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let quic_config = BrokerQuicConfig::new(
        PathBuf::from("../../test_certs/server.pem"),
        PathBuf::from("../../test_certs/server.key"),
    )
    .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap());
    let config = BrokerConfig::default()
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory))
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_max_packet_size(max_packet_size)
        .with_quic(quic_config);
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let quic_addr = broker
        .quic_local_addr()
        .expect("QUIC endpoint must be bound");
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    (quic_addr, handle)
}

async fn concurrent_large_publishes(
    strategy: StreamStrategy,
    publishes: usize,
    payload_bytes: usize,
    max_packet_size: usize,
) {
    let (addr, broker) = start_broker(max_packet_size).await;
    let client = Arc::new(MqttClient::new(format!("budget-{}", Ulid::new())));
    client.set_insecure_tls(true).await;
    client.set_quic_stream_strategy(strategy).await;
    client.connect(&format!("quic://{addr}")).await.unwrap();

    let tasks: Vec<_> = (0..publishes)
        .map(|index| {
            let client = Arc::clone(&client);
            tokio::spawn(async move {
                client
                    .publish_qos0(format!("budget/{index}"), vec![3u8; payload_bytes])
                    .await
            })
        })
        .collect();

    let completed = tokio::time::timeout(DEADLINE, async {
        let mut completed = 0;
        for task in tasks {
            if matches!(task.await, Ok(Ok(_))) {
                completed += 1;
            }
        }
        completed
    })
    .await;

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
