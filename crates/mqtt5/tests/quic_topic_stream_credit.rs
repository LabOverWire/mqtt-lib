#![cfg(all(feature = "broker", feature = "transport-quic"))]

use mqtt5::broker::config::{BrokerConfig, QuicConfig, StorageBackend, StorageConfig};
use mqtt5::broker::{BrokerShutdownHandle, MqttBroker};
use mqtt5::time::Duration;
use mqtt5::transport::StreamStrategy;
use mqtt5::{MqttClient, QoS};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use ulid::Ulid;

const DISTINCT_TOPICS: usize = 160;
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(15);

async fn start_quic_broker(max_streams: Option<u32>) -> (BrokerShutdownHandle, SocketAddr) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_certs");
    let quic = QuicConfig::new(cert_dir.join("server.pem"), cert_dir.join("server.key"))
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"));
    let quic = match max_streams {
        Some(max) => quic.with_max_concurrent_streams(max),
        None => quic,
    };
    let config = BrokerConfig::default()
        .with_storage(StorageConfig::new().with_backend(StorageBackend::Memory))
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_quic(quic);
    let mut broker = MqttBroker::with_config(config).await.expect("start broker");
    let quic_addr = broker.quic_local_addr().expect("QUIC endpoint bound");
    let mut ready = broker.ready_receiver();
    let shutdown = broker.shutdown_handle();
    tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&up| up).await.expect("broker ready");
    (shutdown, quic_addr)
}

async fn per_topic_client(url: &str, role: &str) -> MqttClient {
    let client = MqttClient::new(format!("topic-credit-{role}-{}", Ulid::new()));
    client.set_insecure_tls(true).await;
    client
        .set_quic_stream_strategy(StreamStrategy::DataPerTopic)
        .await;
    Box::pin(client.connect(url))
        .await
        .expect("client connects");
    client
}

async fn first_stalled_publish(client: &MqttClient, topics: &[String], qos: QoS) -> Option<usize> {
    for (index, topic) in topics.iter().enumerate() {
        let published = tokio::time::timeout(
            PUBLISH_TIMEOUT,
            client.publish_qos(topic.as_str(), index.to_string().into_bytes(), qos),
        )
        .await;
        match published {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => panic!("publish {index} on {topic} failed: {e}"),
            Err(_) => return Some(index),
        }
    }
    None
}

async fn stall_on_distinct_topics(
    qos: QoS,
    max_streams: Option<u32>,
    count: usize,
) -> Option<usize> {
    let (shutdown, addr) = start_quic_broker(max_streams).await;
    let client = per_topic_client(&format!("quic://{addr}"), "pub").await;
    let topics: Vec<String> = (0..count).map(|index| format!("many/{index}")).collect();
    let stalled_at = first_stalled_publish(&client, &topics, qos).await;
    if stalled_at.is_none() {
        client.disconnect().await.expect("disconnect");
    }
    shutdown.shutdown();
    stalled_at
}

#[tokio::test]
async fn qos1_publishes_to_more_distinct_topics_than_the_stream_cache_all_complete() {
    assert_eq!(
        stall_on_distinct_topics(QoS::AtLeastOnce, None, DISTINCT_TOPICS).await,
        None
    );
}

#[tokio::test]
async fn qos0_publishes_to_more_distinct_topics_than_the_stream_cache_all_complete() {
    assert_eq!(
        stall_on_distinct_topics(QoS::AtMostOnce, None, DISTINCT_TOPICS).await,
        None
    );
}

#[tokio::test]
async fn qos2_publishes_to_more_distinct_topics_than_the_stream_cache_all_complete() {
    assert_eq!(
        stall_on_distinct_topics(QoS::ExactlyOnce, None, DISTINCT_TOPICS).await,
        None
    );
}

#[tokio::test]
async fn publishes_to_more_distinct_topics_than_a_small_broker_stream_limit_all_complete() {
    assert_eq!(
        stall_on_distinct_topics(QoS::AtLeastOnce, Some(10), 40).await,
        None
    );
}

#[tokio::test]
async fn concurrent_qos1_publishes_to_more_distinct_topics_than_the_stream_cache_all_complete() {
    let (shutdown, addr) = start_quic_broker(None).await;
    let client = per_topic_client(&format!("quic://{addr}"), "concurrent").await;
    let publishes = (0..DISTINCT_TOPICS)
        .map(|index| client.publish_qos1(format!("many/{index}"), index.to_string().into_bytes()));
    let outcomes = tokio::time::timeout(PUBLISH_TIMEOUT, futures::future::join_all(publishes))
        .await
        .expect("every concurrent publish completes");
    let failed: Vec<String> = outcomes
        .into_iter()
        .filter_map(|outcome| outcome.err().map(|e| e.to_string()))
        .collect();
    assert!(failed.is_empty(), "failed publishes: {failed:?}");
    client.disconnect().await.expect("disconnect");
    shutdown.shutdown();
}

#[tokio::test]
async fn an_evicted_topic_opens_a_new_stream_and_keeps_its_order() {
    let (shutdown, addr) = start_quic_broker(None).await;
    let url = format!("quic://{addr}");

    let subscriber = MqttClient::new(format!("topic-credit-sub-{}", Ulid::new()));
    subscriber.set_insecure_tls(true).await;
    Box::pin(subscriber.connect(&url))
        .await
        .expect("subscriber connects");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    subscriber
        .subscribe("many/0", move |message| {
            recorder
                .lock()
                .expect("recorder lock")
                .push(String::from_utf8_lossy(&message.payload).into_owned());
        })
        .await
        .expect("subscribe");

    let publisher = per_topic_client(&url, "revisit").await;
    let first: Vec<String> = ["many/0".to_string()]
        .into_iter()
        .chain((1..=150).map(|index| format!("many/{index}")))
        .collect();
    assert_eq!(
        first_stalled_publish(&publisher, &first, QoS::AtLeastOnce).await,
        None,
        "a publish to a fresh topic stalled"
    );

    let mut revisits = Vec::new();
    for round in 0..5 {
        let payload = format!("revisit-{round}");
        let revisit = tokio::time::timeout(
            PUBLISH_TIMEOUT,
            publisher.publish_qos1("many/0", payload.clone().into_bytes()),
        )
        .await;
        assert!(
            matches!(revisit, Ok(Ok(_))),
            "publish {round} to the evicted topic did not complete"
        );
        revisits.push(payload);
    }

    let expected: Vec<String> = std::iter::once("0".to_string()).chain(revisits).collect();
    for _ in 0..200 {
        if seen.lock().expect("seen lock").len() >= expected.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(*seen.lock().expect("seen lock"), expected);

    publisher.disconnect().await.expect("publisher disconnect");
    subscriber
        .disconnect()
        .await
        .expect("subscriber disconnect");
    shutdown.shutdown();
}
