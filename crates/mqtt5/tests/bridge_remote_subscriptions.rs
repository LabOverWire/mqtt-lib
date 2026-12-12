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

const SHARED_FILTER: &str = "$share/g/b/#";
const BRIDGE_NAME: &str = "removed-filter";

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

fn local_config(remote: SocketAddr, mappings: &[(&str, &str)], storage: &Path) -> BrokerConfig {
    let mut bridge = BridgeConfig::new(BRIDGE_NAME, remote.to_string());
    for (filter, prefix) in mappings {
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
        .with_storage(StorageConfig {
            backend: StorageBackend::File,
            base_dir: storage.to_path_buf(),
            enable_persistence: true,
            ..Default::default()
        });
    config.bridges = vec![bridge];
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
    for _ in 0..150 {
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

async fn wait_for_count(counter: &AtomicUsize, expected: usize) -> usize {
    for _ in 0..100 {
        if counter.load(Ordering::SeqCst) >= expected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    counter.load(Ordering::SeqCst)
}

struct Outcome {
    probed: bool,
    ready: bool,
    sent: usize,
    received_by_other_member: usize,
}

async fn shared_deliveries_after_removing_the_shared_mapping(
    between_restarts: impl FnOnce(&Path),
) -> Outcome {
    let storage = tempfile::tempdir().unwrap();
    let remote = start_session_keeping_remote().await;
    let publisher = MqttClient::new("removed-filter-publisher");
    publisher
        .connect(&format!("mqtt://{}", remote.addr))
        .await
        .unwrap();
    let other_member = MqttClient::new("removed-filter-other-member");
    other_member
        .connect(&format!("mqtt://{}", remote.addr))
        .await
        .unwrap();
    let other_member_count = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&other_member_count);
    other_member
        .subscribe(SHARED_FILTER, move |msg| {
            if msg.topic.starts_with("b/live/") {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        })
        .await
        .unwrap();

    let first = start_broker(local_config(
        remote.addr,
        &[("a/#", "fromA/"), (SHARED_FILTER, "fromB/")],
        storage.path(),
    ))
    .await;
    let (first_watcher, first_received) = watch(first.addr, "first-watcher").await;
    let probed = publish_until_delivered(&publisher, &first_received, "a/probe", "fromA/a/probe")
        .await
        && publish_until_delivered(&publisher, &first_received, "b/probe", "fromB/b/probe").await;
    let _ = first_watcher.disconnect().await;
    first.stop().await;

    between_restarts(storage.path());

    let second = start_broker(local_config(
        remote.addr,
        &[("a/#", "fromA/")],
        storage.path(),
    ))
    .await;
    let (second_watcher, second_received) = watch(second.addr, "second-watcher").await;
    let ready =
        publish_until_delivered(&publisher, &second_received, "a/ready", "fromA/a/ready").await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    let sent = 20;
    for index in 0..sent {
        publisher
            .publish_qos1(format!("b/live/{index}"), b"live".to_vec())
            .await
            .unwrap();
    }
    let received_by_other_member = wait_for_count(&other_member_count, sent).await;

    let _ = second_watcher.disconnect().await;
    let _ = other_member.disconnect().await;
    let _ = publisher.disconnect().await;
    second.stop().await;
    remote.stop().await;

    Outcome {
        probed,
        ready,
        sent,
        received_by_other_member,
    }
}

fn overwrite_bridge_state(storage: &Path, contents: &[u8]) {
    let bridges = storage.join("bridges");
    let files: Vec<_> = std::fs::read_dir(&bridges)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(
        files.len(),
        1,
        "setup: expected one bridge state file under {}, found {files:?}",
        bridges.display()
    );
    std::fs::write(&files[0], contents).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn filter_removed_across_a_restart_is_unsubscribed_on_the_remote() {
    let outcome = shared_deliveries_after_removing_the_shared_mapping(|_| {}).await;
    assert!(
        outcome.probed,
        "setup: the first bridge never delivered through both filters"
    );
    assert!(outcome.ready, "setup: the restarted bridge never delivered");
    assert_eq!(
        outcome.received_by_other_member, outcome.sent,
        "the bridge no longer maps {SHARED_FILTER}, but after its restart the remote still shares that group with the bridge's session: the other member got {} of {} messages",
        outcome.received_by_other_member, outcome.sent
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_starts_when_its_subscription_state_is_corrupt() {
    let outcome = shared_deliveries_after_removing_the_shared_mapping(|storage| {
        overwrite_bridge_state(storage, b"{not json");
    })
    .await;
    assert!(
        outcome.probed,
        "setup: the first bridge never delivered through both filters"
    );
    assert!(
        outcome.ready,
        "a corrupt subscription state file stopped the restarted bridge from delivering"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bridge_starts_when_its_subscription_state_is_empty() {
    let outcome = shared_deliveries_after_removing_the_shared_mapping(|storage| {
        overwrite_bridge_state(storage, b"");
    })
    .await;
    assert!(
        outcome.probed,
        "setup: the first bridge never delivered through both filters"
    );
    assert!(
        outcome.ready,
        "an empty subscription state file stopped the restarted bridge from delivering"
    );
}
