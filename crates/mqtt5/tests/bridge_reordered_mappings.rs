#![cfg(feature = "broker")]

use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection};
use mqtt5::broker::config::StorageBackend;
use mqtt5::broker::{BrokerConfig, BrokerShutdownHandle, MqttBroker, StorageConfig};
use mqtt5::client::MqttClient;
use mqtt5::time::Duration;
use mqtt5::{ConnectOptions, QoS, SubscribeOptions};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

struct RunningBroker {
    addr: SocketAddr,
    task: JoinHandle<()>,
    shutdown: BrokerShutdownHandle,
}

impl RunningBroker {
    async fn stop(self) {
        self.shutdown.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

fn free_port() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

async fn start_broker(config: BrokerConfig) -> RunningBroker {
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let addr = broker.local_addr().unwrap();
    let mut ready = broker.ready_receiver();
    let shutdown = broker.shutdown_handle();
    let task = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    while !*ready.borrow_and_update() {
        ready.changed().await.unwrap();
    }
    RunningBroker {
        addr,
        task,
        shutdown,
    }
}

async fn start_session_keeping_remote() -> RunningBroker {
    start_broker(
        BrokerConfig::default()
            .with_bind_address(free_port())
            .with_storage(StorageConfig {
                backend: StorageBackend::Memory,
                enable_persistence: true,
                ..Default::default()
            }),
    )
    .await
}

fn local_config(remote: SocketAddr, order: &[(&str, &str)]) -> BrokerConfig {
    let mut bridge = BridgeConfig::new("reordered", remote.to_string());
    for (filter, prefix) in order {
        bridge = bridge.add_topic(*filter, BridgeDirection::In, QoS::AtLeastOnce);
        if let Some(mapping) = bridge.topics.last_mut() {
            mapping.local_prefix = Some((*prefix).to_string());
        }
    }
    bridge.initial_reconnect_delay = Duration::from_millis(200);
    bridge.first_retry_delay = Duration::from_millis(100);
    bridge.max_reconnect_delay = Duration::from_millis(300);
    let mut config = BrokerConfig::default()
        .with_bind_address(free_port())
        .with_storage(StorageConfig::new().with_persistence(false));
    config.bridges = vec![bridge];
    config
}

async fn gated_proxy(listener: TcpListener, upstream: SocketAddr, open: Arc<AtomicBool>) {
    while let Ok((mut inbound, _)) = listener.accept().await {
        let open = Arc::clone(&open);
        tokio::spawn(async move {
            while !open.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if let Ok(mut outbound) = TcpStream::connect(upstream).await {
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            }
        });
    }
}

async fn watch(local: SocketAddr, name: &str) -> (MqttClient, Arc<Mutex<Vec<String>>>) {
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    let client = MqttClient::new(name);
    client.connect(&format!("mqtt://{local}")).await.unwrap();
    client
        .subscribe("#", move |msg| sink.lock().unwrap().push(msg.topic.clone()))
        .await
        .unwrap();
    (client, received)
}

async fn wait_for(received: &Arc<Mutex<Vec<String>>>, matches: impl Fn(&str) -> bool) -> bool {
    for _ in 0..150 {
        if received.lock().unwrap().iter().any(|t| matches(t)) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

async fn publish_until_delivered(
    publisher: &MqttClient,
    received: &Arc<Mutex<Vec<String>>>,
    topic: &str,
) -> bool {
    let suffix = format!("/{topic}");
    for _ in 0..25 {
        publisher.publish_qos1(topic, b"r".to_vec()).await.unwrap();
        if wait_for(received, |t| t.ends_with(&suffix)).await {
            return true;
        }
    }
    false
}

async fn queued_routing_after_restart(
    first_order: &[(&str, &str)],
    second_order: &[(&str, &str)],
) -> Vec<String> {
    queued_routing_under(first_order, second_order, "a", "fromA/").await
}

async fn queued_routing_under(
    first_order: &[(&str, &str)],
    second_order: &[(&str, &str)],
    root: &str,
    first_prefix: &str,
) -> Vec<String> {
    let remote = start_session_keeping_remote().await;
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = proxy_listener.local_addr().unwrap();
    let open = Arc::new(AtomicBool::new(true));
    let proxy_task = tokio::spawn(gated_proxy(proxy_listener, remote.addr, Arc::clone(&open)));
    let publisher = MqttClient::new("reordered-publisher");
    publisher
        .connect(&format!("mqtt://{}", remote.addr))
        .await
        .unwrap();

    let first = start_broker(local_config(proxy, first_order)).await;
    let (first_watcher, first_received) = watch(first.addr, "first-watcher").await;
    let mut probed = false;
    for _ in 0..25 {
        publisher
            .publish_qos1(format!("{root}/probe"), b"p".to_vec())
            .await
            .unwrap();
        if wait_for(&first_received, |t| {
            t == format!("{first_prefix}{root}/probe")
        })
        .await
        {
            probed = true;
            break;
        }
    }
    let _ = first_watcher.disconnect().await;
    first.stop().await;
    open.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(500)).await;
    publisher
        .publish_qos1(format!("{root}/x"), b"x".to_vec())
        .await
        .unwrap();

    let second = start_broker(local_config(proxy, second_order)).await;
    let (second_watcher, second_received) = watch(second.addr, "second-watcher").await;
    open.store(true, Ordering::SeqCst);
    let ready =
        publish_until_delivered(&publisher, &second_received, &format!("{root}/ready")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let topics: Vec<String> = second_received
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.ends_with(&format!("/{root}/x")))
        .cloned()
        .collect();
    let _ = second_watcher.disconnect().await;
    let _ = publisher.disconnect().await;
    second.stop().await;
    proxy_task.abort();
    remote.stop().await;

    assert!(
        probed,
        "setup: the bridge never delivered through the first order"
    );
    assert!(ready, "setup: the restarted bridge never delivered");
    topics
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_message_after_restart_with_reordered_mappings_keeps_its_mapping() {
    let topics = queued_routing_after_restart(
        &[("a/#", "fromA/"), ("b/#", "fromB/")],
        &[("b/#", "fromB/"), ("a/#", "fromA/")],
    )
    .await;
    assert_eq!(
        topics,
        vec!["fromA/a/x".to_string()],
        "a/x was queued for the a/# mapping before the restart, but after the mappings were reordered it was routed as {topics:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_message_after_restart_skips_a_newly_added_overlapping_mapping() {
    let topics = queued_routing_after_restart(
        &[("a/#", "fromA/"), ("x/#", "fromX/")],
        &[("a/+", "fromPlus/"), ("a/#", "fromA/")],
    )
    .await;
    assert_eq!(
        topics,
        vec!["fromA/a/x".to_string()],
        "a/x was queued for the a/# mapping before a/+ was added in front of it, but it was routed as {topics:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_message_whose_filter_is_gone_after_restart_is_dropped() {
    let topics = queued_routing_after_restart(
        &[("a/#", "fromA/"), ("x/#", "fromX/")],
        &[("a/+", "fromPlus/"), ("x/#", "fromX/")],
    )
    .await;
    assert!(
        topics.is_empty(),
        "a/x was queued under the a/# filter the restarted bridge no longer has, but it was routed as {topics:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removed_overlapping_filter_does_not_duplicate_live_messages() {
    let remote = start_session_keeping_remote().await;
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = proxy_listener.local_addr().unwrap();
    let open = Arc::new(AtomicBool::new(true));
    let proxy_task = tokio::spawn(gated_proxy(proxy_listener, remote.addr, Arc::clone(&open)));
    let publisher = MqttClient::new("overlap-publisher");
    publisher
        .connect(&format!("mqtt://{}", remote.addr))
        .await
        .unwrap();

    let first = start_broker(local_config(proxy, &[("a/#", "fromA/"), ("a/x", "fromX/")])).await;
    let (first_watcher, first_received) = watch(first.addr, "first-watcher").await;
    let mut probed = false;
    for _ in 0..25 {
        publisher.publish_qos1("a/x", b"p".to_vec()).await.unwrap();
        if wait_for(&first_received, |t| t == "fromX/a/x").await
            && wait_for(&first_received, |t| t == "fromA/a/x").await
        {
            probed = true;
            break;
        }
    }
    let _ = first_watcher.disconnect().await;
    first.stop().await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let second = start_broker(local_config(proxy, &[("a/#", "fromA/")])).await;
    let (second_watcher, second_received) = watch(second.addr, "second-watcher").await;
    let ready = publish_until_delivered(&publisher, &second_received, "a/ready").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    second_received.lock().unwrap().clear();
    publisher
        .publish_qos1("a/x", b"live".to_vec())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let topics: Vec<String> = second_received
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.ends_with("/a/x"))
        .cloned()
        .collect();
    let _ = second_watcher.disconnect().await;
    let _ = publisher.disconnect().await;
    second.stop().await;
    proxy_task.abort();
    remote.stop().await;

    assert!(
        probed,
        "setup: the first bridge never delivered through both filters"
    );
    assert!(ready, "setup: the second bridge never delivered");
    assert_eq!(
        topics,
        vec!["fromA/a/x".to_string()],
        "live a/x after removing the a/x mapping was routed as {topics:?}"
    );
}

async fn backlog_after_upgrade(
    old_subscriptions: &[(&str, u32)],
    upgraded_order: &[(&str, &str)],
) -> Vec<String> {
    let remote = start_session_keeping_remote().await;
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = proxy_listener.local_addr().unwrap();
    let open = Arc::new(AtomicBool::new(false));
    let proxy_task = tokio::spawn(gated_proxy(proxy_listener, remote.addr, Arc::clone(&open)));
    let publisher = MqttClient::new("positional-publisher");
    publisher
        .connect(&format!("mqtt://{}", remote.addr))
        .await
        .unwrap();

    let old_bridge = MqttClient::new("bridge-reordered");
    old_bridge
        .connect_with_options(
            &format!("mqtt://{}", remote.addr),
            ConnectOptions::new("bridge-reordered")
                .with_clean_start(false)
                .with_session_expiry_interval(300)
                .with_automatic_reconnect(false),
        )
        .await
        .unwrap();
    for (filter, identifier) in old_subscriptions {
        old_bridge
            .subscribe_with_options(
                *filter,
                SubscribeOptions {
                    qos: QoS::AtLeastOnce,
                    subscription_identifier: Some(*identifier),
                    ..Default::default()
                },
                |_| {},
            )
            .await
            .unwrap();
    }
    old_bridge.disconnect().await.unwrap();
    publisher.publish_qos1("a/x", b"x".to_vec()).await.unwrap();

    let upgraded = start_broker(local_config(proxy, upgraded_order)).await;
    let (watcher, received) = watch(upgraded.addr, "upgraded-watcher").await;
    open.store(true, Ordering::SeqCst);
    let ready = publish_until_delivered(&publisher, &received, "a/ready").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut topics: Vec<String> = received
        .lock()
        .unwrap()
        .iter()
        .filter(|t| t.ends_with("/a/x"))
        .cloned()
        .collect();
    topics.sort();
    let _ = watcher.disconnect().await;
    let _ = publisher.disconnect().await;
    upgraded.stop().await;
    proxy_task.abort();
    remote.stop().await;

    assert!(ready, "setup: the upgraded bridge never delivered");
    topics
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_message_with_a_positional_identifier_from_before_the_upgrade_is_routed_by_topic() {
    let topics = backlog_after_upgrade(&[("a/#", 2)], &[("a/#", "fromA/")]).await;
    assert_eq!(
        topics,
        vec!["fromA/a/x".to_string()],
        "a/x was queued under positional identifier 2 before the upgrade, but it was routed as {topics:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_messages_with_positional_identifiers_of_overlapping_filters_reach_each_mapping_once(
) {
    let topics = backlog_after_upgrade(
        &[("a/#", 1), ("a/+", 2)],
        &[("a/#", "fromA/"), ("a/+", "fromP/")],
    )
    .await;
    assert_eq!(
        topics,
        vec!["fromA/a/x".to_string(), "fromP/a/x".to_string()],
        "a/x was queued once under positional identifier 1 (a/#) and once under 2 (a/+), with the mappings in the same order after the upgrade, but it was routed as {topics:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_message_keeps_its_mapping_when_a_filter_with_a_colliding_hash_is_added() {
    let topics = queued_routing_under(
        &[("t/62216/#", "fromX/")],
        &[("t/62216/#", "fromX/"), ("t/14819/#", "fromY/")],
        "t/62216",
        "fromX/",
    )
    .await;
    assert_eq!(
        topics,
        vec!["fromX/t/62216/x".to_string()],
        "t/14819/# and t/62216/# hash to the same identifier; adding t/14819/# moved t/62216/# to the next identifier, and the queued t/62216/x was routed as {topics:?}"
    );
}
