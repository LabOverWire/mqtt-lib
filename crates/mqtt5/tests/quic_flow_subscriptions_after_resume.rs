#![cfg(all(feature = "broker", feature = "transport-quic"))]

use mqtt5::broker::config::{BrokerConfig, QuicConfig, StorageBackend, StorageConfig};
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{BrokerShutdownHandle, MqttBroker};
use mqtt5::time::Duration;
use mqtt5::transport::StreamStrategy;
use mqtt5::{ConnectOptions, MqttClient, QoS};
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::Poll;
use ulid::Ulid;

async fn start_broker() -> (BrokerShutdownHandle, SocketAddr, Arc<MessageRouter>) {
    start_broker_with_streams(1000).await
}

async fn start_broker_with_streams(
    max_streams: u32,
) -> (BrokerShutdownHandle, SocketAddr, Arc<MessageRouter>) {
    let (shutdown, addr, _tcp, router) = launch_broker(max_streams).await;
    (shutdown, addr, router)
}

async fn launch_broker(
    max_streams: u32,
) -> (
    BrokerShutdownHandle,
    SocketAddr,
    SocketAddr,
    Arc<MessageRouter>,
) {
    launch_limited_broker(max_streams, 0).await
}

async fn launch_limited_broker(
    max_streams: u32,
    max_subscriptions: usize,
) -> (
    BrokerShutdownHandle,
    SocketAddr,
    SocketAddr,
    Arc<MessageRouter>,
) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_certs");
    let quic = QuicConfig::new(cert_dir.join("server.pem"), cert_dir.join("server.key"))
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind"))
        .with_max_concurrent_streams(max_streams);
    let config = BrokerConfig::default()
        .with_storage(StorageConfig::new().with_backend(StorageBackend::Memory))
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_max_subscriptions_per_client(max_subscriptions)
        .with_quic(quic);
    let mut broker = MqttBroker::with_config(config).await.expect("broker");
    let addr = broker.quic_local_addr().expect("quic addr");
    let tcp = broker.local_addr().expect("tcp addr");
    let router = broker.router();
    let mut ready = broker.ready_receiver();
    let shutdown = broker.shutdown_handle();
    tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&up| up).await.expect("ready");
    (shutdown, addr, tcp, router)
}

fn options(id: &str, clean: bool) -> ConnectOptions {
    ConnectOptions::new(id)
        .with_clean_start(clean)
        .with_session_expiry_interval(600)
}

async fn flow_client(id: &str) -> MqttClient {
    let client = MqttClient::new(id);
    client.set_insecure_tls(true).await;
    client
        .set_quic_stream_strategy(StreamStrategy::DataPerTopic)
        .await;
    client
}

async fn plain_sender(url: &str) -> MqttClient {
    let sender = MqttClient::new(format!("resume-sender-{}", Ulid::new()));
    sender.set_insecure_tls(true).await;
    Box::pin(sender.connect(url)).await.expect("sender");
    sender
}

async fn send_five(url: &str, received: &AtomicUsize) -> usize {
    let sender = plain_sender(url).await;
    for _ in 0..5 {
        sender
            .publish_qos("keep/x", b"m".to_vec(), QoS::AtLeastOnce)
            .await
            .expect("send");
    }
    for _ in 0..40 {
        if received.load(Ordering::Relaxed) >= 5 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    sender.disconnect().await.expect("sender disconnect");
    received.load(Ordering::Relaxed)
}

async fn unsubscribe_after_resume(first_flow_headers: bool, fill: usize) -> usize {
    let (shutdown, addr, router) = start_broker().await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(first_flow_headers).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("first connect");
    client.subscribe("keep/x", |_| {}).await.expect("subscribe");
    assert_eq!(router.subscription_count_for_client(&id).await, 1);
    client.disconnect().await.expect("disconnect");

    client.set_quic_flow_headers(true).await;
    let resumed = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("second connect");
    assert!(resumed.session_present, "session resumed");
    for index in 0..fill {
        client
            .publish_qos(format!("fill/{index}"), b"f".to_vec(), QoS::AtLeastOnce)
            .await
            .expect("fill");
    }
    client.unsubscribe("keep/x").await.expect("unsubscribe");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let left = router.subscription_count_for_client(&id).await;
    tracing::info!(first_flow_headers, fill, left, "unsubscribe after resume");
    client.disconnect().await.expect("disconnect 2");
    shutdown.shutdown();
    left
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscription_without_flow_is_unsubscribed_after_resume() {
    assert_eq!(unsubscribe_after_resume(false, 0).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscription_without_flow_is_unsubscribed_after_resume_and_100_topics() {
    assert_eq!(unsubscribe_after_resume(false, 100).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_subscription_is_unsubscribed_after_resume_and_another_topic() {
    assert_eq!(unsubscribe_after_resume(true, 1).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_subscription_is_unsubscribed_after_resume_and_100_topics() {
    assert_eq!(unsubscribe_after_resume(true, 100).await, 0);
}

async fn deliveries_after_resume_and_resubscribe(other_topic_first: bool) -> (usize, usize) {
    let (shutdown, addr, router) = start_broker().await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(true).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("first connect");
    client.subscribe("keep/x", |_| {}).await.expect("subscribe");
    client.disconnect().await.expect("disconnect");

    let resumed = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("second connect");
    assert!(resumed.session_present);
    if other_topic_first {
        client
            .publish_qos("other/y", b"o".to_vec(), QoS::AtLeastOnce)
            .await
            .expect("other publish");
    }
    let received = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&received);
    client
        .subscribe("keep/x", move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        })
        .await
        .expect("resubscribe");
    let subscriptions = router.subscription_count_for_client(&id).await;
    let delivered = send_five(&url, &received).await;
    tracing::info!(
        other_topic_first,
        subscriptions,
        delivered,
        "resubscribe after resume"
    );
    client.disconnect().await.expect("disconnect 2");
    shutdown.shutdown();
    (subscriptions, delivered)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resubscribe_after_resume_delivers_once() {
    assert_eq!(deliveries_after_resume_and_resubscribe(false).await, (1, 5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resubscribe_after_resume_and_another_topic_delivers_once() {
    assert_eq!(deliveries_after_resume_and_resubscribe(true).await, (1, 5));
}

async fn delivered_after_resume(wait: Duration) -> usize {
    let (shutdown, addr, _router) = start_broker().await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(true).await;
    client.set_quic_flow_expire(Duration::from_secs(2)).await;
    let received = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&received);
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("first connect");
    client
        .subscribe("keep/x", move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        })
        .await
        .expect("subscribe");
    client.disconnect().await.expect("disconnect");
    let resumed = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("second connect");
    assert!(resumed.session_present);
    tokio::time::sleep(wait).await;
    let delivered = send_five(&url, &received).await;
    tracing::info!(?wait, delivered, "delivered after resume");
    client.disconnect().await.expect("disconnect 2");
    shutdown.shutdown();
    delivered
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_flow_subscription_delivers_immediately() {
    assert_eq!(delivered_after_resume(Duration::ZERO).await, 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resumed_flow_subscription_delivers_after_flow_expire_interval() {
    assert_eq!(delivered_after_resume(Duration::from_secs(4)).await, 5);
}

async fn subscription_without_flow_after_an_unresumed_connection(first_topic: &str) -> bool {
    let (shutdown, addr, router) = start_broker().await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(true).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("first connect");
    client
        .publish_qos(first_topic, b"p".to_vec(), QoS::AtLeastOnce)
        .await
        .expect("first publish");
    client.disconnect().await.expect("disconnect");

    let fresh = Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("second connect");
    assert!(!fresh.session_present);
    client.disconnect().await.expect("disconnect 2");

    let resumed = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("third connect");
    assert!(resumed.session_present);
    client.subscribe("keep/x", |_| {}).await.expect("subscribe");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(router.has_subscription(&id, "keep/x").await);
    let without_flow = router.has_flow_subscription(&id, "keep/x", None).await;
    tracing::info!(
        first_topic,
        without_flow,
        "subscription after an unresumed connection"
    );
    client.disconnect().await.expect("disconnect 3");
    shutdown.shutdown();
    without_flow
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_topic_after_an_unresumed_connection_gets_a_flow() {
    assert!(!subscription_without_flow_after_an_unresumed_connection("other/y").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn topic_used_before_an_unresumed_connection_gets_a_flow_after_resume() {
    assert!(!subscription_without_flow_after_an_unresumed_connection("keep/x").await);
}

async fn per_publish_stream_after_resume(first_flow_headers: bool) -> bool {
    let (shutdown, addr, _router) = start_broker_with_streams(4).await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(first_flow_headers).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("first connect");
    for index in 0..4 {
        client
            .publish_qos(format!("t/{index}"), b"f".to_vec(), QoS::AtLeastOnce)
            .await
            .expect("topic publish");
    }
    client.disconnect().await.expect("disconnect");

    client.set_quic_flow_headers(true).await;
    client
        .set_quic_stream_strategy(StreamStrategy::DataPerPublish)
        .await;
    let resumed = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("second connect");
    assert!(resumed.session_present);
    let sent = tokio::time::timeout(
        Duration::from_secs(5),
        client.publish_qos("z", b"d".to_vec(), QoS::AtLeastOnce),
    )
    .await;
    let completed = matches!(sent, Ok(Ok(_)));
    tracing::info!(
        first_flow_headers,
        completed,
        "per publish stream after resume"
    );
    tokio::time::timeout(Duration::from_secs(2), client.disconnect())
        .await
        .ok();
    shutdown.shutdown();
    completed
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_publish_stream_after_resume_without_topic_flows() {
    assert!(per_publish_stream_after_resume(false).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_publish_stream_after_resume_with_topic_flows() {
    assert!(per_publish_stream_after_resume(true).await);
}

async fn flow_subscription_after_resume_with(strategy: StreamStrategy) -> (usize, usize, usize) {
    let (shutdown, addr, router) = start_broker().await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(true).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("first connect");
    client.subscribe("keep/x", |_| {}).await.expect("subscribe");
    client.disconnect().await.expect("disconnect");

    client.set_quic_stream_strategy(strategy).await;
    let resumed = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("second connect");
    assert!(resumed.session_present);
    let received = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&received);
    client
        .subscribe("keep/x", move |_| {
            counter.fetch_add(1, Ordering::Relaxed);
        })
        .await
        .expect("resubscribe");
    let subscriptions = router.subscription_count_for_client(&id).await;
    let delivered = send_five(&url, &received).await;
    client.unsubscribe("keep/x").await.expect("unsubscribe");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let left = router.subscription_count_for_client(&id).await;
    tracing::info!(
        ?strategy,
        subscriptions,
        delivered,
        left,
        "flow subscription after resume"
    );
    client.disconnect().await.expect("disconnect 2");
    shutdown.shutdown();
    (subscriptions, delivered, left)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_subscription_after_resume_with_the_same_strategy() {
    assert_eq!(
        flow_subscription_after_resume_with(StreamStrategy::DataPerTopic).await,
        (1, 5, 0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_subscription_after_resume_with_control_only() {
    assert_eq!(
        flow_subscription_after_resume_with(StreamStrategy::ControlOnly).await,
        (1, 5, 0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_subscription_after_resume_with_per_publish_streams() {
    assert_eq!(
        flow_subscription_after_resume_with(StreamStrategy::DataPerPublish).await,
        (1, 5, 0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_subscription_replaced_over_tcp_is_unsubscribed_after_quic_resume() {
    let (shutdown, quic, tcp, router) = launch_broker(1000).await;
    let quic_url = format!("quic://{quic}");
    let tcp_url = format!("mqtt://{tcp}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(true).await;
    Box::pin(client.connect_with_options(&quic_url, options(&id, true)))
        .await
        .expect("quic connect");
    client.subscribe("keep/x", |_| {}).await.expect("subscribe");
    client.disconnect().await.expect("disconnect");

    let fresh = Box::pin(client.connect_with_options(&tcp_url, options(&id, true)))
        .await
        .expect("tcp connect");
    assert!(!fresh.session_present);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after_tcp = router.subscription_count_for_client(&id).await;
    client.disconnect().await.expect("disconnect 2");

    let resumed = Box::pin(client.connect_with_options(&quic_url, options(&id, false)))
        .await
        .expect("quic resume");
    assert!(resumed.session_present);
    client.unsubscribe("keep/x").await.expect("unsubscribe");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let left = router.subscription_count_for_client(&id).await;
    tracing::info!(after_tcp, left, "quic, tcp clean start, quic resume");
    client.disconnect().await.expect("disconnect 3");
    shutdown.shutdown();
    assert_eq!((after_tcp, left), (1, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_subscription_is_unsubscribed_after_its_topic_got_a_flow() {
    let (shutdown, addr, router) = start_broker().await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(true).await;
    client
        .set_quic_stream_strategy(StreamStrategy::ControlOnly)
        .await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("first connect");
    client.subscribe("keep/x", |_| {}).await.expect("subscribe");
    client.disconnect().await.expect("disconnect");

    client
        .set_quic_stream_strategy(StreamStrategy::DataPerTopic)
        .await;
    let second = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("second connect");
    assert!(second.session_present);
    client
        .publish_qos("keep/x", b"p".to_vec(), QoS::AtLeastOnce)
        .await
        .expect("publish");
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.disconnect().await.expect("disconnect 2");

    client
        .set_quic_stream_strategy(StreamStrategy::ControlOnly)
        .await;
    let third = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("third connect");
    assert!(third.session_present);
    client.unsubscribe("keep/x").await.expect("unsubscribe");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let left = router.subscription_count_for_client(&id).await;
    tracing::info!(left, "control subscription after its topic got a flow");
    client.disconnect().await.expect("disconnect 3");
    shutdown.shutdown();
    assert_eq!(left, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_taken_over_under_another_client_id_keeps_one_subscription() {
    let (shutdown, addr, router) = start_broker().await;
    let url = format!("quic://{addr}");
    let first_id = format!("resume-{}", Ulid::new());
    let second_id = format!("resume-{}", Ulid::new());

    let other = MqttClient::new(second_id.clone());
    other.set_insecure_tls(true).await;
    Box::pin(other.connect_with_options(&url, options(&second_id, true)))
        .await
        .expect("other connect");
    other
        .subscribe("keep/x", |_| {})
        .await
        .expect("other subscribe");
    other.disconnect().await.expect("other disconnect");

    let client = flow_client(&first_id).await;
    client.set_quic_flow_headers(true).await;
    Box::pin(client.connect_with_options(&url, options(&first_id, true)))
        .await
        .expect("connect under the first id");
    client
        .subscribe("keep/x", |_| {})
        .await
        .expect("subscribe under the first id");
    client.disconnect().await.expect("disconnect");

    client
        .set_quic_stream_strategy(StreamStrategy::ControlOnly)
        .await;
    Box::pin(client.connect_with_options(&url, options(&second_id, false)))
        .await
        .expect("connect under the second id");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let held = router.subscription_count_for_client(&second_id).await;
    tracing::info!(held, "session taken over under another client id");
    client.disconnect().await.expect("disconnect 2");
    shutdown.shutdown();
    assert_eq!(held, 1);
}

async fn control_subscription_after_its_topic_got_a_flow(
    max_subscriptions: usize,
    resubscribe: bool,
) -> (usize, usize) {
    let (shutdown, addr, _tcp, router) = launch_limited_broker(1000, max_subscriptions).await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(true).await;
    client
        .set_quic_stream_strategy(StreamStrategy::ControlOnly)
        .await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("first connect");
    client.subscribe("keep/x", |_| {}).await.expect("subscribe");
    client.disconnect().await.expect("disconnect");

    client
        .set_quic_stream_strategy(StreamStrategy::DataPerTopic)
        .await;
    let resumed = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("second connect");
    assert!(resumed.session_present);
    client
        .publish_qos("keep/x", b"p".to_vec(), QoS::AtLeastOnce)
        .await
        .expect("publish");
    if resubscribe {
        let again = client.subscribe("keep/x", |_| {}).await;
        tracing::info!(?again, "resubscribe");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let held = router.subscription_count_for_client(&id).await;
    client.unsubscribe("keep/x").await.ok();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let left = router.subscription_count_for_client(&id).await;
    tracing::info!(
        max_subscriptions,
        resubscribe,
        held,
        left,
        "control subscription"
    );
    client.disconnect().await.ok();
    shutdown.shutdown();
    (held, left)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_subscription_is_unsubscribed_on_the_connection_its_topic_got_a_flow() {
    assert_eq!(
        control_subscription_after_its_topic_got_a_flow(1, false).await,
        (1, 0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_subscription_is_unsubscribed_after_a_resubscribe_at_the_subscription_limit() {
    assert_eq!(
        control_subscription_after_its_topic_got_a_flow(1, true).await,
        (1, 0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_subscription_resubscribed_after_its_topic_got_a_flow_is_held_once() {
    assert_eq!(
        control_subscription_after_its_topic_got_a_flow(0, true).await,
        (1, 0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscribe_refused_on_a_topic_flow_leaves_the_filter_on_the_control_stream() {
    let (shutdown, addr, _tcp, router) = launch_limited_broker(1000, 1).await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_client(&id).await;
    client.set_quic_flow_headers(true).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("first connect");
    client.subscribe("held/a", |_| {}).await.expect("subscribe");
    let refused = client.subscribe("other/b", |_| {}).await.is_err();
    client.unsubscribe("held/a").await.expect("unsubscribe");
    client.disconnect().await.expect("disconnect");

    client
        .set_quic_stream_strategy(StreamStrategy::ControlOnly)
        .await;
    let resumed = Box::pin(client.connect_with_options(&url, options(&id, false)))
        .await
        .expect("second connect");
    assert!(resumed.session_present);
    client
        .subscribe("other/b", |_| {})
        .await
        .expect("subscribe after resume");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let on_control = router.has_flow_subscription(&id, "other/b", None).await;
    tracing::info!(refused, on_control, "refused subscribe");
    client.disconnect().await.ok();
    shutdown.shutdown();
    assert_eq!((refused, on_control), (true, true));
}

async fn flow_header_client(id: &str, strategy: StreamStrategy) -> MqttClient {
    let client = MqttClient::new(id);
    client.set_insecure_tls(true).await;
    client.set_quic_flow_headers(true).await;
    client.set_quic_stream_strategy(strategy).await;
    client
}

async fn ready_after_one_poll<F: Future + Unpin>(future: &mut F) -> bool {
    std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut *future).poll(cx).is_ready())).await
}

async fn resubscribe_after_its_topic_got_a_flow(
    client: &MqttClient,
    url: &str,
    id: &str,
    router: &MessageRouter,
) -> usize {
    client.disconnect().await.expect("disconnect");
    client
        .set_quic_stream_strategy(StreamStrategy::DataPerTopic)
        .await;
    let resumed = Box::pin(client.connect_with_options(url, options(id, false)))
        .await
        .expect("resume");
    assert!(resumed.session_present);
    client
        .publish_qos("b/x", b"p".to_vec(), QoS::AtLeastOnce)
        .await
        .expect("publish");
    client.subscribe("b/x", |_| {}).await.expect("resubscribe");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let held = router.subscription_count_for_client(id).await;
    tracing::info!(held, "after resubscribe");
    held
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_subscribe_leaves_a_later_granted_subscribe_of_the_same_filter_recorded() {
    let (shutdown, addr, _tcp, router) = launch_limited_broker(1000, 1).await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_header_client(&id, StreamStrategy::ControlOnly).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("connect");
    client.subscribe("a/x", |_| {}).await.expect("subscribe a");

    let mut refused = Box::pin(client.subscribe("b/x", |_| {}));
    assert!(!ready_after_one_poll(&mut refused).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.unsubscribe("a/x").await.expect("unsubscribe a");
    client
        .subscribe("b/x", |_| {})
        .await
        .expect("granted subscribe b");
    assert!(refused.await.is_err());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(router.subscription_count_for_client(&id).await, 1);

    let held = resubscribe_after_its_topic_got_a_flow(&client, &url, &id, &router).await;
    client.disconnect().await.ok();
    shutdown.shutdown();
    assert_eq!(held, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_subscribe_leaves_a_later_granted_subscribe_of_the_same_filter_recorded() {
    let (shutdown, addr, _tcp, router) = launch_limited_broker(1000, 0).await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_header_client(&id, StreamStrategy::ControlOnly).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("connect");

    let mut cancelled = Box::pin(client.subscribe("b/x", |_| {}));
    assert!(!ready_after_one_poll(&mut cancelled).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    client
        .subscribe("b/x", |_| {})
        .await
        .expect("granted subscribe b");
    drop(cancelled);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(router.subscription_count_for_client(&id).await, 1);

    let held = resubscribe_after_its_topic_got_a_flow(&client, &url, &id, &router).await;
    client.disconnect().await.ok();
    shutdown.shutdown();
    assert_eq!(held, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_granted_subscribe_without_a_concurrent_one_is_held_once_after_a_resubscribe() {
    let (shutdown, addr, _tcp, router) = launch_limited_broker(1000, 1).await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_header_client(&id, StreamStrategy::ControlOnly).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("connect");
    client.subscribe("a/x", |_| {}).await.expect("subscribe a");
    client.unsubscribe("a/x").await.expect("unsubscribe a");
    client.subscribe("b/x", |_| {}).await.expect("subscribe b");

    let held = resubscribe_after_its_topic_got_a_flow(&client, &url, &id, &router).await;
    client.disconnect().await.ok();
    shutdown.shutdown();
    assert_eq!(held, 1);
}

async fn subscribe_refused_across_a_clean_start(settle_before_reconnect: bool) -> usize {
    let (shutdown, addr, _tcp, router) = launch_limited_broker(1000, 1).await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_header_client(&id, StreamStrategy::DataPerTopic).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("connect");
    client.subscribe("a/x", |_| {}).await.expect("subscribe a");

    let mut refused = Box::pin(client.subscribe("b/x", |_| {}));
    assert!(!ready_after_one_poll(&mut refused).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    if settle_before_reconnect {
        assert!((&mut refused).await.is_err());
    }
    client.disconnect().await.expect("disconnect");
    let fresh = Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("clean connect");
    assert!(!fresh.session_present);
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.unsubscribe("a/x").await.ok();
    client
        .subscribe("b/x", |_| {})
        .await
        .expect("subscribe b in the new session");
    tokio::time::sleep(Duration::from_millis(200)).await;
    if !settle_before_reconnect {
        assert!(refused.await.is_err());
    }

    client.unsubscribe("b/x").await.ok();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let left = router.subscription_count_for_client(&id).await;
    tracing::info!(settle_before_reconnect, left, "after unsubscribe");
    client.disconnect().await.ok();
    shutdown.shutdown();
    left
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscribe_refused_after_a_clean_start_leaves_the_new_sessions_record() {
    assert_eq!(subscribe_refused_across_a_clean_start(false).await, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscribe_refused_before_a_clean_start_leaves_the_new_sessions_record() {
    assert_eq!(subscribe_refused_across_a_clean_start(true).await, 0);
}

async fn subscribe_then_unsubscribe(drop_before_suback: bool) -> (usize, usize) {
    let (shutdown, addr, router) = start_broker().await;
    let url = format!("quic://{addr}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_header_client(&id, StreamStrategy::DataPerTopic).await;
    Box::pin(client.connect_with_options(&url, options(&id, true)))
        .await
        .expect("connect");

    let mut subscribe = Box::pin(client.subscribe("drop/x", |_| {}));
    let mut acknowledged = false;
    for _ in 0..20 {
        if ready_after_one_poll(&mut subscribe).await {
            acknowledged = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        if router.subscription_count_for_client(&id).await >= 1 {
            break;
        }
    }
    if drop_before_suback {
        assert!(!acknowledged);
        drop(subscribe);
    } else if !acknowledged {
        subscribe.await.expect("subscribe");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after_subscribe = router.subscription_count_for_client(&id).await;

    client.unsubscribe("drop/x").await.ok();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after_unsubscribe = router.subscription_count_for_client(&id).await;
    tracing::info!(
        drop_before_suback,
        after_subscribe,
        after_unsubscribe,
        "subscribe then unsubscribe"
    );
    client.disconnect().await.ok();
    shutdown.shutdown();
    (after_subscribe, after_unsubscribe)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscribe_dropped_before_its_suback_is_unsubscribed_on_its_flow() {
    assert_eq!(subscribe_then_unsubscribe(true).await, (1, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_acknowledged_subscribe_is_unsubscribed_on_its_flow() {
    assert_eq!(subscribe_then_unsubscribe(false).await, (1, 0));
}

async fn refused_over_tcp_then_unsubscribed_over_quic(drop_before_suback: bool) -> (usize, usize) {
    let (shutdown, quic, tcp, router) = launch_limited_broker(1000, 1).await;
    let quic_url = format!("quic://{quic}");
    let tcp_url = format!("mqtt://{tcp}");
    let id = format!("resume-{}", Ulid::new());
    let client = flow_header_client(&id, StreamStrategy::DataPerTopic).await;
    Box::pin(client.connect_with_options(&quic_url, options(&id, true)))
        .await
        .expect("quic connect");
    client.subscribe("keep/x", |_| {}).await.expect("subscribe");
    client.disconnect().await.expect("disconnect");

    let resumed = Box::pin(client.connect_with_options(&tcp_url, options(&id, false)))
        .await
        .expect("tcp resume");
    assert!(resumed.session_present);
    let mut again = Box::pin(client.subscribe("keep/x", |_| {}));
    assert!(!ready_after_one_poll(&mut again).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    if drop_before_suback {
        drop(again);
    } else {
        assert!(again.await.is_err());
    }
    let after_tcp = router.subscription_count_for_client(&id).await;
    client.disconnect().await.expect("disconnect 2");

    let resumed = Box::pin(client.connect_with_options(&quic_url, options(&id, false)))
        .await
        .expect("quic resume");
    assert!(resumed.session_present);
    client.unsubscribe("keep/x").await.ok();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let left = router.subscription_count_for_client(&id).await;
    tracing::info!(
        drop_before_suback,
        after_tcp,
        left,
        "refused over tcp, unsubscribed over quic"
    );
    client.disconnect().await.ok();
    shutdown.shutdown();
    (after_tcp, left)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_subscribe_dropped_before_its_suback_leaves_the_flow_subscription_unsubscribable()
{
    assert_eq!(
        refused_over_tcp_then_unsubscribed_over_quic(true).await,
        (1, 0)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_awaited_refused_subscribe_leaves_the_flow_subscription_unsubscribable() {
    assert_eq!(
        refused_over_tcp_then_unsubscribed_over_quic(false).await,
        (1, 0)
    );
}
