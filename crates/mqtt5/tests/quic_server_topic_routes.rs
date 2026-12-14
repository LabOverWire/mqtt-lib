#![cfg(feature = "broker")]
#![cfg(feature = "transport-quic")]

use mqtt5::broker::config::{
    BrokerConfig, QuicConfig, ServerDeliveryStrategy, StorageBackend, StorageConfig,
};
use mqtt5::broker::MqttBroker;
use mqtt5::time::Duration;
use mqtt5::transport::StreamStrategy;
use mqtt5::{ConnectionEvent, MqttClient, QoS};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use ulid::Ulid;

const TOPICS: usize = 150;

type Received = Arc<Mutex<Vec<(String, Vec<u8>, Option<u64>)>>>;

async fn broker_url() -> String {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = BrokerConfig::default()
        .with_storage(StorageConfig::new().with_backend(StorageBackend::Memory))
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_server_delivery_strategy(ServerDeliveryStrategy::PerTopic)
        .with_quic(
            QuicConfig::new(
                PathBuf::from("../../test_certs/server.pem"),
                PathBuf::from("../../test_certs/server.key"),
            )
            .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap()),
        );
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let url = format!("quic://{}", broker.quic_local_addr().unwrap());
    let mut ready = broker.ready_receiver();
    tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&up| up).await.unwrap();
    url
}

async fn client(url: &str, strategy: StreamStrategy, stream_limit: Option<usize>) -> MqttClient {
    let client = MqttClient::new(format!("routes-{}", Ulid::new()));
    client.set_insecure_tls(true).await;
    client.set_quic_stream_strategy(strategy).await;
    client
        .set_quic_flow_headers(strategy == StreamStrategy::DataPerTopic)
        .await;
    client.set_quic_max_streams(stream_limit).await;
    Box::pin(client.connect(url)).await.unwrap();
    client
}

async fn count_disconnects(client: &MqttClient) -> Arc<AtomicUsize> {
    let disconnects = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&disconnects);
    client
        .on_connection_event(move |event| {
            if matches!(event, ConnectionEvent::Disconnected { .. }) {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        })
        .await
        .unwrap();
    disconnects
}

async fn subscribe(client: &MqttClient, filter: &str, received: &Received) {
    let sink = Arc::clone(received);
    client
        .subscribe(filter, move |message| {
            sink.lock().unwrap().push((
                message.topic.clone(),
                message.payload.clone(),
                message.stream_id,
            ));
        })
        .await
        .unwrap();
}

async fn wait_for(received: &Received, count: usize) {
    for _ in 0..400 {
        if received.lock().unwrap().len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn publish_rounds(publisher: &MqttClient, rounds: u8) {
    for round in 0..rounds {
        for topic in 0..TOPICS {
            publisher
                .publish_qos(format!("route/{topic}"), vec![round], QoS::AtLeastOnce)
                .await
                .unwrap();
        }
    }
}

fn assert_each_topic_in_order(received: &Received, rounds: u8) {
    let received = received.lock().unwrap();
    for topic in 0..TOPICS {
        let name = format!("route/{topic}");
        let payloads: Vec<u8> = received
            .iter()
            .filter(|(topic, ..)| *topic == name)
            .map(|(_, payload, _)| payload[0])
            .collect();
        assert_eq!(payloads, (0..rounds).collect::<Vec<_>>(), "{name}");
    }
}

async fn every_topic_arrives(stream_limit: Option<usize>) {
    let url = broker_url().await;
    let subscriber = client(&url, StreamStrategy::ControlOnly, stream_limit).await;
    let publisher = client(&url, StreamStrategy::ControlOnly, None).await;
    let disconnects = count_disconnects(&subscriber).await;
    let received = Received::default();
    subscribe(&subscriber, "route/#", &received).await;

    publish_rounds(&publisher, 2).await;
    wait_for(&received, TOPICS * 2).await;

    assert_each_topic_in_order(&received, 2);
    assert_eq!(disconnects.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn more_topics_than_stream_routes_are_all_delivered() {
    every_topic_arrives(None).await;
}

#[tokio::test]
async fn a_subscriber_with_few_streams_gets_every_topic() {
    every_topic_arrives(Some(20)).await;
}

#[tokio::test]
async fn every_retained_topic_is_delivered_to_a_new_subscriber() {
    let url = broker_url().await;
    let publisher = client(&url, StreamStrategy::ControlOnly, None).await;
    for topic in 0..TOPICS {
        publisher
            .publish_retain(format!("route/{topic}"), vec![0])
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    let subscriber = client(&url, StreamStrategy::ControlOnly, None).await;
    let disconnects = count_disconnects(&subscriber).await;
    let received = Received::default();
    subscribe(&subscriber, "route/#", &received).await;
    wait_for(&received, TOPICS).await;

    assert_each_topic_in_order(&received, 1);
    assert_eq!(disconnects.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn flow_subscriptions_past_the_stream_limit_are_delivered() {
    let url = broker_url().await;
    let subscriber = client(&url, StreamStrategy::DataPerTopic, Some(2)).await;
    let publisher = client(&url, StreamStrategy::ControlOnly, None).await;
    let disconnects = count_disconnects(&subscriber).await;
    let received = Received::default();
    for topic in 0..5 {
        subscribe(&subscriber, &format!("flow/{topic}"), &received).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    for topic in 0..5 {
        publisher
            .publish_qos(format!("flow/{topic}"), vec![0], QoS::AtLeastOnce)
            .await
            .unwrap();
    }
    wait_for(&received, 5).await;

    let received = received.lock().unwrap();
    assert_eq!(received.len(), 5);
    assert!(
        received.iter().any(|(.., stream)| stream.is_some()),
        "at least one flow was delivered on its own server stream"
    );
    assert_eq!(disconnects.load(Ordering::SeqCst), 0);
}
