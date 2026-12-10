#![cfg(all(feature = "broker", feature = "transport-quic"))]

use mqtt5::broker::config::{BrokerConfig, QuicConfig, StorageBackend, StorageConfig};
use mqtt5::broker::{BrokerShutdownHandle, MqttBroker};
use mqtt5::time::Duration;
use mqtt5::transport::StreamStrategy;
use mqtt5::{MqttClient, QoS};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use ulid::Ulid;

const DISTINCT_TOPICS: usize = 160;
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(15);
const COLD_PUBLISH_BOUND: usize = 1_000_000;

async fn start_quic_broker(max_streams: Option<u32>) -> (BrokerShutdownHandle, SocketAddr) {
    start_quic_broker_with_window(max_streams, None).await
}

async fn start_quic_broker_with_window(
    max_streams: Option<u32>,
    stream_receive_window: Option<u32>,
) -> (BrokerShutdownHandle, SocketAddr) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_certs");
    let quic = QuicConfig::new(cert_dir.join("server.pem"), cert_dir.join("server.key"))
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"));
    let quic = match max_streams {
        Some(max) => quic.with_max_concurrent_streams(max),
        None => quic,
    };
    let quic = match stream_receive_window {
        Some(window) => quic.with_stream_receive_window(window),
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
async fn qos1_publishes_to_more_distinct_topics_than_a_small_broker_stream_limit_all_complete() {
    assert_eq!(
        stall_on_distinct_topics(QoS::AtLeastOnce, Some(10), 40).await,
        None
    );
}

#[tokio::test]
async fn qos2_publishes_to_more_distinct_topics_than_a_small_broker_stream_limit_all_complete() {
    assert_eq!(
        stall_on_distinct_topics(QoS::ExactlyOnce, Some(10), 40).await,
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
async fn a_revisited_topic_completes_in_order_after_its_route_was_evicted() {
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

struct HotTopicRun {
    inversions: Vec<usize>,
    received: Vec<usize>,
    cold_sent: usize,
}

async fn hot_topics_under_cold_churn(
    max_streams: u32,
    hot_topics: usize,
    per_topic: u32,
    cold_topics: usize,
) -> HotTopicRun {
    let (shutdown, addr) = start_quic_broker(Some(max_streams)).await;
    let url = format!("quic://{addr}");

    let subscriber = MqttClient::new(format!("topic-credit-sub-{}", Ulid::new()));
    subscriber.set_insecure_tls(true).await;
    Box::pin(subscriber.connect(&url))
        .await
        .expect("subscriber connects");
    let seen: Arc<Mutex<Vec<Vec<u32>>>> = Arc::new(Mutex::new(vec![Vec::new(); hot_topics]));
    let recorder = Arc::clone(&seen);
    subscriber
        .subscribe("hot/#", move |message| {
            let topic: usize = message
                .topic
                .trim_start_matches("hot/")
                .parse()
                .expect("numeric topic");
            let value: u32 = String::from_utf8_lossy(&message.payload)
                .parse()
                .expect("numeric payload");
            recorder.lock().expect("recorder lock")[topic].push(value);
        })
        .await
        .expect("subscribe");

    let publisher = Arc::new(per_topic_client(&url, "hot").await);
    let cold_publisher = Arc::clone(&publisher);
    let cold_completed = Arc::new(AtomicUsize::new(0));
    let cold_counter = Arc::clone(&cold_completed);
    let cold = tokio::spawn(async move {
        for index in 0..COLD_PUBLISH_BOUND {
            let topic = format!("cold/{}", index % cold_topics);
            let outcome = tokio::time::timeout(
                PUBLISH_TIMEOUT,
                cold_publisher.publish_qos(topic, b"c".to_vec(), QoS::AtMostOnce),
            )
            .await;
            if matches!(outcome, Ok(Ok(_))) {
                cold_counter.fetch_add(1, Ordering::Relaxed);
            }
        }
    });

    let early = hot_topics / 2;
    let start_hot = |topic: usize| {
        let publisher = Arc::clone(&publisher);
        tokio::spawn(async move {
            for value in 0..per_topic {
                tokio::time::timeout(
                    PUBLISH_TIMEOUT,
                    publisher.publish_qos(
                        format!("hot/{topic}"),
                        value.to_string().into_bytes(),
                        QoS::AtMostOnce,
                    ),
                )
                .await
                .expect("hot publish completes")
                .expect("hot publish succeeds");
            }
        })
    };
    let mut hot: Vec<_> = (0..early).map(start_hot).collect();
    let pressure = usize::try_from(max_streams).expect("stream limit fits usize") * 2;
    for _ in 0..400 {
        if cold_completed.load(Ordering::Relaxed) > pressure {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    hot.extend((early..hot_topics).map(start_hot));
    for task in hot {
        task.await.expect("hot publisher task");
    }
    cold.abort();
    let cold_sent = cold_completed.load(Ordering::Relaxed);

    let expected = hot_topics * per_topic as usize;
    for _ in 0..400 {
        if seen
            .lock()
            .expect("seen lock")
            .iter()
            .map(Vec::len)
            .sum::<usize>()
            >= expected
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let seen = seen.lock().expect("seen lock").clone();
    shutdown.shutdown();
    HotTopicRun {
        inversions: seen
            .iter()
            .map(|values| values.windows(2).filter(|pair| pair[1] < pair[0]).count())
            .collect(),
        received: seen.iter().map(Vec::len).collect(),
        cold_sent,
    }
}

fn assert_stream_limit_was_under_pressure(run: &HotTopicRun, max_streams: u32) {
    let limit = usize::try_from(max_streams).expect("stream limit fits usize");
    assert!(
        run.cold_sent > limit * 2,
        "only {} cold publishes completed; the broker stream limit was never under pressure",
        run.cold_sent
    );
}

fn assert_every_hot_message_arrived(run: &HotTopicRun, per_topic: u32) {
    assert!(
        run.received
            .iter()
            .all(|&count| count == per_topic as usize),
        "hot topics lost messages, received per topic: {:?}",
        run.received
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_topics_keep_their_order_while_cold_topics_exhaust_a_small_broker_stream_limit() {
    let run = hot_topics_under_cold_churn(10, 4, 3000, 40).await;
    assert_stream_limit_was_under_pressure(&run, 10);
    assert!(
        run.inversions.iter().all(|&count| count == 0),
        "hot topics arrived out of order while {} cold publishes churned, inversions per topic: {:?}",
        run.cold_sent,
        run.inversions
    );
    assert_every_hot_message_arrived(&run, 3000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn busy_topics_deliver_everything_while_cold_topics_exhaust_the_default_broker_stream_limit()
{
    let run = hot_topics_under_cold_churn(100, 60, 300, COLD_PUBLISH_BOUND).await;
    assert_stream_limit_was_under_pressure(&run, 100);
    assert_every_hot_message_arrived(&run, 300);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscription_sent_on_a_topic_flow_survives_broker_stream_limit_pressure() {
    let (shutdown, addr) = start_quic_broker(Some(10)).await;
    let url = format!("quic://{addr}");
    let client = flow_client(&url, "flowsub").await;
    let received = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&received);
    client
        .subscribe("flow/sub", move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        })
        .await
        .expect("subscribe");

    let topics: Vec<String> = (0..30).map(|index| format!("other/{index}")).collect();
    assert_eq!(
        first_stalled_publish(&client, &topics, QoS::AtLeastOnce).await,
        None
    );

    let sent = received_from_sender(&url, "flow/sub", &received).await;
    assert_eq!(received.load(Ordering::Relaxed), sent);

    client.disconnect().await.expect("client disconnect");
    shutdown.shutdown();
}

async fn flow_client(url: &str, role: &str) -> MqttClient {
    let client = MqttClient::new(format!("topic-credit-{role}-{}", Ulid::new()));
    client.set_insecure_tls(true).await;
    client
        .set_quic_stream_strategy(StreamStrategy::DataPerTopic)
        .await;
    client.set_quic_flow_headers(true).await;
    Box::pin(client.connect(url))
        .await
        .expect("client connects");
    client
}

async fn received_from_sender(url: &str, topic: &str, received: &AtomicUsize) -> usize {
    let sender = MqttClient::new(format!("topic-credit-sender-{}", Ulid::new()));
    sender.set_insecure_tls(true).await;
    Box::pin(sender.connect(url))
        .await
        .expect("sender connects");
    let sent = 5;
    for _ in 0..sent {
        sender
            .publish_qos(topic, b"m".to_vec(), QoS::AtLeastOnce)
            .await
            .expect("sender publish");
    }
    for _ in 0..80 {
        if received.load(Ordering::Relaxed) >= sent {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    sender.disconnect().await.expect("sender disconnect");
    sent
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flow_subscription_on_the_control_stream_receives_until_it_is_unsubscribed() {
    let (shutdown, addr) = start_quic_broker(Some(10)).await;
    let url = format!("quic://{addr}");
    let client = flow_client(&url, "late-flowsub").await;

    let topics: Vec<String> = (0..30).map(|index| format!("other/{index}")).collect();
    assert_eq!(
        first_stalled_publish(&client, &topics, QoS::AtMostOnce).await,
        None
    );

    let received = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&received);
    tokio::time::timeout(
        PUBLISH_TIMEOUT,
        client.subscribe("late/sub", move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        }),
    )
    .await
    .expect("subscribe completes")
    .expect("subscribe succeeds");

    let sent = received_from_sender(&url, "late/sub", &received).await;
    assert_eq!(received.load(Ordering::Relaxed), sent);

    tokio::time::timeout(PUBLISH_TIMEOUT, client.unsubscribe("late/sub"))
        .await
        .expect("unsubscribe completes")
        .expect("unsubscribe succeeds");
    received_from_sender(&url, "late/sub", &received).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        received.load(Ordering::Relaxed),
        sent,
        "messages arrived after the unsubscribe"
    );

    client.disconnect().await.expect("client disconnect");
    shutdown.shutdown();
}

async fn fresh_topics_wait_after_control_routes_flush(payload_size: usize) -> usize {
    let (shutdown, addr) = start_quic_broker_with_window(Some(1), Some(8192)).await;
    let client = per_topic_client(&format!("quic://{addr}"), "drain").await;
    let cached: Vec<String> = (0..100).map(|index| format!("cached/{index}")).collect();
    assert_eq!(
        first_stalled_publish(&client, &cached, QoS::AtMostOnce).await,
        None
    );

    let busy: Vec<_> = (1..100)
        .map(|index| {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .publish_qos(
                        format!("cached/{index}"),
                        vec![7u8; payload_size],
                        QoS::AtMostOnce,
                    )
                    .await
                    .is_ok()
            })
        })
        .collect();
    tokio::time::sleep(Duration::from_micros(200)).await;
    let fresh: Vec<_> = (0..5)
        .map(|index| {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .publish_qos(
                        format!("fresh/{index}"),
                        vec![7u8; payload_size],
                        QoS::AtMostOnce,
                    )
                    .await
                    .is_ok()
            })
        })
        .collect();
    for task in busy {
        assert!(
            tokio::time::timeout(PUBLISH_TIMEOUT, task)
                .await
                .expect("a publish to a cached topic completes")
                .expect("cached publisher task"),
            "a publish to a cached topic failed"
        );
    }
    for _ in 0..80 {
        if fresh.iter().all(tokio::task::JoinHandle::is_finished) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let waiting = fresh.iter().filter(|task| !task.is_finished()).count();
    shutdown.shutdown();
    waiting
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_topics_proceed_once_the_control_stream_flushes_a_cache_full_of_control_routes() {
    for round in 0..4 {
        let waiting = fresh_topics_wait_after_control_routes_flush(8000).await;
        assert_eq!(
            waiting, 0,
            "round {round}: {waiting} publishes to new topics still waited 2 s after every cached publish completed"
        );
    }
}
