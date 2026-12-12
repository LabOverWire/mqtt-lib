#![cfg(feature = "broker")]

use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection};
use mqtt5::broker::config::StorageBackend;
use mqtt5::broker::{BrokerConfig, BrokerShutdownHandle, MqttBroker, StorageConfig};
use mqtt5::client::MqttClient;
use mqtt5::time::Duration;
use mqtt5::{MqttError, QoS};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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
    let began = std::time::Instant::now();
    let mut broker = loop {
        match MqttBroker::with_config(config.clone()).await {
            Err(MqttError::Configuration(message))
                if message.contains("is already in use by another broker")
                    && began.elapsed() < Duration::from_secs(2) =>
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            started => break started.unwrap(),
        }
    };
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

fn bridge(name: &str, remote: SocketAddr, mappings: &[&str], prefix: &str) -> BridgeConfig {
    let mut bridge = BridgeConfig::new(name, remote.to_string());
    for filter in mappings {
        bridge = bridge.add_topic(*filter, BridgeDirection::In, QoS::AtLeastOnce);
        if let Some(mapping) = bridge.topics.last_mut() {
            mapping.local_prefix = Some(prefix.to_string());
        }
    }
    bridge.initial_reconnect_delay = Duration::from_millis(200);
    bridge.first_retry_delay = Duration::from_millis(100);
    bridge.max_reconnect_delay = Duration::from_millis(300);
    bridge
}

fn local_config(storage: &Path, bridges: Vec<BridgeConfig>) -> BrokerConfig {
    let mut config = BrokerConfig::default()
        .with_bind_address(free_port())
        .with_storage(StorageConfig {
            backend: StorageBackend::File,
            base_dir: storage.to_path_buf(),
            enable_persistence: true,
            ..Default::default()
        });
    config.bridges = bridges;
    config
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

async fn wait_for(received: &Arc<Mutex<Vec<String>>>, topic: &str) -> bool {
    for _ in 0..100 {
        if received.lock().unwrap().iter().any(|t| t == topic) {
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
    expected: &str,
) -> bool {
    for _ in 0..25 {
        publisher.publish_qos1(topic, b"r".to_vec()).await.unwrap();
        if wait_for(received, expected).await {
            return true;
        }
    }
    false
}

async fn member(
    remote: SocketAddr,
    id: &str,
    filter: &str,
    prefix: &'static str,
) -> (MqttClient, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&count);
    let client = MqttClient::new(id);
    client.connect(&format!("mqtt://{remote}")).await.unwrap();
    client
        .subscribe(filter, move |msg| {
            if msg.topic.starts_with(prefix) {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        })
        .await
        .unwrap();
    (client, count)
}

async fn shared_deliveries_after_restart(
    first_name: &str,
    second_name: &str,
) -> (usize, usize, usize) {
    let storage = tempfile::tempdir().unwrap();
    let remote = start_broker(
        BrokerConfig::default()
            .with_bind_address(free_port())
            .with_storage(StorageConfig {
                backend: StorageBackend::Memory,
                enable_persistence: true,
                ..Default::default()
            }),
    )
    .await;
    let publisher = MqttClient::new("collision-publisher");
    publisher
        .connect(&format!("mqtt://{}", remote.addr))
        .await
        .unwrap();
    let (x_member, x_count) =
        member(remote.addr, "collision-x-member", "$share/g/x/#", "x/live/").await;
    let (y_member, y_count) =
        member(remote.addr, "collision-y-member", "$share/h/y/#", "y/live/").await;

    let first = start_broker(local_config(
        storage.path(),
        vec![
            bridge(first_name, remote.addr, &["k/#", "$share/g/x/#"], "one/"),
            bridge(second_name, remote.addr, &["k/#", "$share/h/y/#"], "two/"),
        ],
    ))
    .await;
    let (watcher, received) = watch(first.addr, "collision-watcher-1").await;
    for (topic, expected) in [
        ("x/p", "one/x/p"),
        ("y/p", "two/y/p"),
        ("k/p", "one/k/p"),
        ("k/p", "two/k/p"),
    ] {
        assert!(
            publish_until_delivered(&publisher, &received, topic, expected).await,
            "setup: {expected} never delivered"
        );
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _ = watcher.disconnect().await;
    first.stop().await;
    let files: Vec<_> = std::fs::read_dir(storage.path().join("bridges"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(files.len(), 2, "state files after the first run: {files:?}");

    let second = start_broker(local_config(
        storage.path(),
        vec![
            bridge(first_name, remote.addr, &["k/#"], "one/"),
            bridge(second_name, remote.addr, &["k/#"], "two/"),
        ],
    ))
    .await;
    let (watcher, received) = watch(second.addr, "collision-watcher-2").await;
    assert!(publish_until_delivered(&publisher, &received, "k/r", "one/k/r").await);
    assert!(publish_until_delivered(&publisher, &received, "k/r", "two/k/r").await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let sent = 20;
    for index in 0..sent {
        publisher
            .publish_qos1(format!("x/live/{index}"), b"l".to_vec())
            .await
            .unwrap();
        publisher
            .publish_qos1(format!("y/live/{index}"), b"l".to_vec())
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let _ = watcher.disconnect().await;
    let _ = x_member.disconnect().await;
    let _ = y_member.disconnect().await;
    let _ = publisher.disconnect().await;
    second.stop().await;
    remote.stop().await;
    (
        sent,
        x_count.load(Ordering::SeqCst),
        y_count.load(Ordering::SeqCst),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_distinct_names_keep_separate_state() {
    let (sent, x, y) = shared_deliveries_after_restart("edge1", "edge2").await;
    assert_eq!(
        (x, y),
        (sent, sent),
        "control: other members got x {x} y {y} of {sent}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridges_whose_names_differ_only_in_case_keep_separate_state() {
    let (sent, x, y) = shared_deliveries_after_restart("edge", "Edge").await;
    assert_eq!(
        (x, y),
        (sent, sent),
        "after the restart one of 'edge' and 'Edge' still holds its removed shared filter: other members got x {x} y {y} of {sent}"
    );
}
