#![cfg(all(feature = "broker", feature = "transport-quic"))]

use mqtt5::broker::config::{BrokerConfig, QuicConfig, StorageBackend, StorageConfig};
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{BrokerShutdownHandle, MqttBroker};
use mqtt5::time::Duration;
use mqtt5::transport::StreamStrategy;
use mqtt5::{ConnectOptions, MqttClient, QoS};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use ulid::Ulid;

const MORE_TOPICS_THAN_THE_CACHE: usize = 150;
const LISTENERS: usize = 20;

async fn start_quic_broker() -> (BrokerShutdownHandle, SocketAddr) {
    let (shutdown, quic_addr, router) = start_quic_broker_with_router().await;
    drop(router);
    (shutdown, quic_addr)
}

async fn start_quic_broker_with_router() -> (BrokerShutdownHandle, SocketAddr, Arc<MessageRouter>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_certs");
    let quic = QuicConfig::new(cert_dir.join("server.pem"), cert_dir.join("server.key"))
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"))
        .with_max_concurrent_streams(1000);
    let config = BrokerConfig::default()
        .with_storage(StorageConfig::new().with_backend(StorageBackend::Memory))
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_quic(quic);
    let mut broker = MqttBroker::with_config(config).await.expect("start broker");
    let quic_addr = broker.quic_local_addr().expect("QUIC endpoint bound");
    let router = broker.router();
    let mut ready = broker.ready_receiver();
    let shutdown = broker.shutdown_handle();
    tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&up| up).await.expect("broker ready");
    (shutdown, quic_addr, router)
}

async fn client(url: &str, role: &str, strategy: StreamStrategy, flow_headers: bool) -> MqttClient {
    let client = MqttClient::new(format!("topic-route-{role}-{}", Ulid::new()));
    client.set_insecure_tls(true).await;
    client.set_quic_stream_strategy(strategy).await;
    client.set_quic_flow_headers(flow_headers).await;
    Box::pin(client.connect(url))
        .await
        .expect("client connects");
    client
}

async fn hot_topic_values_after_cache_churn(rounds: u32, per_round: u32) -> (Vec<u32>, u32) {
    let (shutdown, addr) = start_quic_broker().await;
    let url = format!("quic://{addr}");
    let subscriber = client(&url, "sub", StreamStrategy::ControlOnly, false).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    subscriber
        .subscribe("route/hot", move |message| {
            let value: u32 = String::from_utf8_lossy(&message.payload)
                .parse()
                .expect("numeric payload");
            recorder.lock().expect("recorder lock").push(value);
        })
        .await
        .expect("subscribe");
    let mut listeners = Vec::new();
    for index in 0..LISTENERS {
        let listener = client(
            &url,
            &format!("listener{index}"),
            StreamStrategy::ControlOnly,
            false,
        )
        .await;
        listener
            .subscribe("route/hot", |_| {})
            .await
            .expect("listener subscribe");
        listeners.push(listener);
    }

    let publisher = client(&url, "pub", StreamStrategy::DataPerTopic, false).await;
    let mut value = 0;
    for round in 0..rounds {
        for _ in 0..per_round {
            publisher
                .publish_qos("route/hot", value.to_string().into_bytes(), QoS::AtMostOnce)
                .await
                .expect("hot publish");
            value += 1;
        }
        for index in 0..MORE_TOPICS_THAN_THE_CACHE {
            publisher
                .publish_qos(
                    format!("route/fill/{round}/{index}"),
                    b"f".to_vec(),
                    QoS::AtMostOnce,
                )
                .await
                .expect("fill publish");
        }
    }

    let last = value - 1;
    for _ in 0..400 {
        if seen.lock().expect("seen lock").contains(&last) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let seen = seen.lock().expect("seen lock").clone();
    publisher.disconnect().await.expect("publisher disconnect");
    for listener in listeners {
        listener.disconnect().await.expect("listener disconnect");
    }
    subscriber
        .disconnect()
        .await
        .expect("subscriber disconnect");
    shutdown.shutdown();
    (seen, last)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_topic_keeps_its_order_while_more_topics_than_the_stream_cache_are_published() {
    let (seen, last) = hot_topic_values_after_cache_churn(8, 2000).await;
    let inversions = seen.windows(2).filter(|pair| pair[1] < pair[0]).count();
    assert_eq!(
        inversions,
        0,
        "the hot topic arrived out of order: {inversions} inversions in {} messages",
        seen.len()
    );
    assert!(
        seen.contains(&last),
        "the last hot message ({last}) never arrived; received {}",
        seen.len()
    );
}

async fn delivered_after_churn(churn: usize) -> usize {
    let (shutdown, addr) = start_quic_broker().await;
    let url = format!("quic://{addr}");
    let subscriber = client(&url, "flowsub", StreamStrategy::DataPerTopic, true).await;
    let received = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&received);
    subscriber
        .subscribe("route/keep", move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        })
        .await
        .expect("subscribe");
    for index in 0..churn {
        subscriber
            .publish_qos(
                format!("route/churn/{index}"),
                b"c".to_vec(),
                QoS::AtLeastOnce,
            )
            .await
            .expect("churn publish");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let sender = client(&url, "sender", StreamStrategy::ControlOnly, false).await;
    let sent = 5;
    for _ in 0..sent {
        sender
            .publish_qos("route/keep", b"m".to_vec(), QoS::AtLeastOnce)
            .await
            .expect("sender publish");
    }
    for _ in 0..40 {
        if received.load(Ordering::Relaxed) >= sent {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    sender.disconnect().await.expect("sender disconnect");
    subscriber
        .disconnect()
        .await
        .expect("subscriber disconnect");
    shutdown.shutdown();
    received.load(Ordering::Relaxed)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscription_sent_on_a_topic_flow_delivers_without_cache_churn() {
    assert_eq!(delivered_after_churn(0).await, 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscription_sent_on_a_topic_flow_keeps_delivering_after_more_topics_than_the_stream_cache(
) {
    assert_eq!(delivered_after_churn(MORE_TOPICS_THAN_THE_CACHE).await, 5);
}

async fn subscriptions_left_after_resumed_unsubscribe(topics_before_unsubscribe: usize) -> usize {
    let (shutdown, addr, router) = start_quic_broker_with_router().await;
    let url = format!("quic://{addr}");
    let id = format!("topic-route-resume-{}", Ulid::new());
    let options = |clean_start| {
        ConnectOptions::new(id.clone())
            .with_clean_start(clean_start)
            .with_session_expiry_interval(600)
    };
    let client = MqttClient::new(id.clone());
    client.set_insecure_tls(true).await;
    client
        .set_quic_stream_strategy(StreamStrategy::DataPerTopic)
        .await;
    client.set_quic_flow_headers(false).await;
    Box::pin(client.connect_with_options(&url, options(true)))
        .await
        .expect("first connection");
    client
        .subscribe("keep/x", |_| {})
        .await
        .expect("subscribe without a flow");
    client.disconnect().await.expect("first disconnect");

    client.set_quic_flow_headers(true).await;
    let resumed = Box::pin(client.connect_with_options(&url, options(false)))
        .await
        .expect("second connection");
    assert!(
        resumed.session_present,
        "setup: the session was not resumed"
    );
    for index in 0..topics_before_unsubscribe {
        client
            .publish_qos(format!("fill/{index}"), b"f".to_vec(), QoS::AtLeastOnce)
            .await
            .expect("publish to a new topic");
    }
    client.unsubscribe("keep/x").await.expect("unsubscribe");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let left = router.subscription_count_for_client(&id).await;
    client.disconnect().await.expect("second disconnect");
    shutdown.shutdown();
    left
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unsubscribe_after_resume_removes_a_subscription_held_without_a_flow() {
    assert_eq!(subscriptions_left_after_resumed_unsubscribe(0).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unsubscribe_after_every_topic_route_is_owned_removes_a_subscription_held_without_a_flow(
) {
    let left = subscriptions_left_after_resumed_unsubscribe(MORE_TOPICS_THAN_THE_CACHE).await;
    assert_eq!(
        left, 0,
        "after {MORE_TOPICS_THAN_THE_CACHE} topics took every route, the UNSUBSCRIBE for a filter that owns no route went on a shared topic flow, which the broker matches by flow id, and the subscription stayed"
    );
}
