#![cfg(feature = "broker")]

use mqtt5::broker::config::{BrokerConfig, StorageBackend as StorageKind, StorageConfig};
use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{BrokerShutdownHandle, FileBackend, MqttBroker, StorageBackend};
use mqtt5::error::Result;
use mqtt5::packet::publish::PublishPacket;
use mqtt5::{MqttClient, PublishOptions, QoS};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::task::JoinHandle;

const TOPIC: &str = "expiry/retained";
const PAYLOAD: &[u8] = b"retained-payload";
const CLEANUP_INTERVAL: Duration = Duration::from_millis(200);
const RACE_ITERATIONS: u32 = 100;
const RACE_TOPICS: u32 = 16;

struct RunningBroker {
    addr: SocketAddr,
    shutdown: BrokerShutdownHandle,
    run: JoinHandle<Result<()>>,
}

impl RunningBroker {
    async fn stop(self) {
        self.shutdown.shutdown();
        self.run
            .await
            .expect("broker task joins")
            .expect("broker run returns cleanly");
    }
}

async fn start_on(dir: &Path) -> RunningBroker {
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"))
        .with_storage(
            StorageConfig::new()
                .with_backend(StorageKind::File)
                .with_base_dir(dir.to_path_buf())
                .with_cleanup_interval(CLEANUP_INTERVAL),
        );
    let mut broker = MqttBroker::with_config(config)
        .await
        .expect("broker builds");
    let addr = broker.local_addr().expect("broker address");
    let mut ready = broker.ready_receiver();
    let shutdown = broker.shutdown_handle();
    let run = tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&up| up).await.expect("broker ready");
    RunningBroker {
        addr,
        shutdown,
        run,
    }
}

async fn publish_retained(addr: SocketAddr, expiry: Option<u32>) {
    let client = MqttClient::new("expiry-publisher");
    client
        .connect(&format!("mqtt://{addr}"))
        .await
        .expect("publisher connects");
    let mut options = PublishOptions {
        qos: QoS::AtLeastOnce,
        retain: true,
        ..Default::default()
    };
    options.properties.message_expiry_interval = expiry;
    client
        .publish_with_options(TOPIC, PAYLOAD.to_vec(), options)
        .await
        .expect("publish");
    client.disconnect().await.expect("publisher disconnects");
}

async fn collect_retained(addr: SocketAddr) -> Vec<(Vec<u8>, Option<u32>)> {
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    let client = MqttClient::new("expiry-subscriber");
    client
        .connect(&format!("mqtt://{addr}"))
        .await
        .expect("subscriber connects");
    client
        .subscribe("expiry/#", move |msg| {
            sink.lock()
                .expect("lock")
                .push((msg.payload.clone(), msg.properties.message_expiry_interval));
        })
        .await
        .expect("subscribe");
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.disconnect().await.expect("subscriber disconnects");
    let snapshot = received.lock().expect("lock").clone();
    snapshot
}

fn retained_file(dir: &Path, topic: &str) -> PathBuf {
    dir.join("retained")
        .join(format!("{}.json", topic.replace('/', "%2F")))
}

fn retained_file_exists(dir: &Path) -> bool {
    retained_file(dir, TOPIC).exists()
}

async fn sleep_until(start: Instant, since_publish: Duration) {
    if let Some(remaining) = since_publish.checked_sub(start.elapsed()) {
        tokio::time::sleep(remaining).await;
    }
}

async fn wait_for_file_removal(dir: &Path, deadline: Duration) -> bool {
    wait_for_removal_of(&[retained_file(dir, TOPIC)], deadline).await
}

async fn wait_for_removal_of(files: &[PathBuf], deadline: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < deadline {
        if files.iter().all(|file| !file.exists()) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    files.iter().all(|file| !file.exists())
}

#[tokio::test]
async fn expired_retained_message_is_not_delivered_after_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let first = start_on(dir.path()).await;
    let published = Instant::now();
    publish_retained(first.addr, Some(2)).await;
    first.stop().await;
    let second = start_on(dir.path()).await;
    sleep_until(published, Duration::from_millis(3500)).await;
    let received = collect_retained(second.addr).await;
    second.stop().await;
    assert!(
        received.is_empty(),
        "a retained message whose 2 s expiry passed was delivered after a restart: {received:?}"
    );
}

#[tokio::test]
async fn control_expired_retained_message_is_not_delivered_without_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let broker = start_on(dir.path()).await;
    let published = Instant::now();
    publish_retained(broker.addr, Some(2)).await;
    sleep_until(published, Duration::from_millis(3500)).await;
    let received = collect_retained(broker.addr).await;
    broker.stop().await;
    assert!(
        received.is_empty(),
        "a retained message whose 2 s expiry passed was delivered: {received:?}"
    );
}

#[tokio::test]
async fn control_retained_message_without_expiry_is_delivered_after_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let first = start_on(dir.path()).await;
    publish_retained(first.addr, None).await;
    first.stop().await;
    let second = start_on(dir.path()).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let received = collect_retained(second.addr).await;
    second.stop().await;
    assert_eq!(received, vec![(PAYLOAD.to_vec(), None)]);
}

#[tokio::test]
async fn remaining_expiry_interval_is_delivered_after_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let first = start_on(dir.path()).await;
    let published = Instant::now();
    publish_retained(first.addr, Some(10)).await;
    first.stop().await;
    let second = start_on(dir.path()).await;
    sleep_until(published, Duration::from_millis(3000)).await;
    let subscribed_after = published.elapsed().as_secs_f64();
    let received = collect_retained(second.addr).await;
    let collected_after = published.elapsed().as_secs_f64();
    second.stop().await;
    assert_eq!(
        received.len(),
        1,
        "expected one retained message: {received:?}"
    );
    let (payload, remaining) = &received[0];
    assert_eq!(payload.as_slice(), PAYLOAD);
    let remaining = f64::from(remaining.expect("remaining expiry interval is delivered"));
    let lowest = (10.0 - collected_after).floor() - 1.0;
    let highest = (10.0 - subscribed_after).ceil();
    assert!(
        (lowest..=highest).contains(&remaining),
        "remaining interval {remaining} outside {lowest}..={highest}"
    );
}

#[tokio::test]
async fn expired_retained_file_is_removed_by_cleanup_after_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let first = start_on(dir.path()).await;
    let published = Instant::now();
    publish_retained(first.addr, Some(1)).await;
    first.stop().await;
    assert!(retained_file_exists(dir.path()));
    let second = start_on(dir.path()).await;
    sleep_until(published, Duration::from_millis(2100)).await;
    let removed = wait_for_file_removal(dir.path(), Duration::from_secs(2)).await;
    second.stop().await;
    assert!(
        removed,
        "the expired retained file stayed on disk after a restart"
    );
}

#[tokio::test]
async fn expired_retained_file_is_removed_by_cleanup_without_restart() {
    let dir = tempfile::tempdir().expect("temp dir");
    let broker = start_on(dir.path()).await;
    let published = Instant::now();
    publish_retained(broker.addr, Some(1)).await;
    assert!(retained_file_exists(dir.path()));
    sleep_until(published, Duration::from_millis(2100)).await;
    let removed = wait_for_file_removal(dir.path(), Duration::from_secs(2)).await;
    broker.stop().await;
    assert!(removed, "the expired retained file stayed on disk");
}

fn retained_message(
    topic: &str,
    payload: &[u8],
    expiry: Option<u32>,
    age_secs: u64,
) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, payload.to_vec(), QoS::AtMostOnce);
    packet.retain = true;
    let mut message = RetainedMessage::new(packet);
    message.message_expiry_interval = expiry;
    message.stored_at_secs -= age_secs;
    message.recompute_expiry();
    message
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expiry_cleanup_never_deletes_a_concurrently_stored_value() {
    let dir = tempfile::tempdir().expect("temp dir");
    let backend = Arc::new(FileBackend::new(dir.path()).await.expect("backend opens"));
    let topics: Vec<String> = (0..RACE_TOPICS).map(|n| format!("race/{n}")).collect();
    let mut deleted = 0u32;
    for iteration in 0..RACE_ITERATIONS {
        for topic in &topics {
            backend
                .store_retained_message(topic, retained_message(topic, b"expired", Some(1), 10))
                .await
                .expect("store expired value");
        }
        let fresh = format!("fresh-{iteration}").into_bytes();
        let cleaner = {
            let backend = Arc::clone(&backend);
            tokio::spawn(async move { backend.cleanup_expired().await })
        };
        let writers: Vec<_> = topics
            .iter()
            .map(|topic| {
                let backend = Arc::clone(&backend);
                let topic = topic.clone();
                let fresh = fresh.clone();
                tokio::spawn(async move {
                    backend
                        .store_retained_message(&topic, retained_message(&topic, &fresh, None, 0))
                        .await
                })
            })
            .collect();
        cleaner
            .await
            .expect("cleanup joins")
            .expect("cleanup succeeds");
        for writer in writers {
            writer.await.expect("store joins").expect("store succeeds");
        }
        for topic in &topics {
            match backend
                .get_retained_message(topic)
                .await
                .expect("read back")
            {
                Some(message) => assert_eq!(message.payload, fresh),
                None => deleted += 1,
            }
        }
    }
    backend.shutdown().await.expect("backend shuts down");
    assert_eq!(
        deleted, 0,
        "expiry cleanup deleted a freshly stored retained value {deleted} times in {RACE_ITERATIONS} rounds of {RACE_TOPICS} topics"
    );
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .expect("clock after the epoch")
        .as_secs()
}

fn stored_retained(topic: &str, stored_at_secs: u64, expiry: u32) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, PAYLOAD.to_vec(), QoS::AtMostOnce);
    packet.retain = true;
    let mut message = RetainedMessage::new(packet);
    message.message_expiry_interval = Some(expiry);
    message.stored_at_secs = stored_at_secs;
    message.expires_at = None;
    message
}

async fn write_retained_files(dir: &Path, messages: Vec<RetainedMessage>) {
    let backend = FileBackend::new(dir).await.expect("backend opens");
    for message in messages {
        let topic = message.topic.clone();
        backend
            .store_retained_message(&topic, message)
            .await
            .expect("store retained file");
    }
    backend.shutdown().await.expect("backend shuts down");
}

#[tokio::test]
async fn out_of_range_stored_time_is_treated_as_expired() {
    let dir = tempfile::tempdir().expect("temp dir");
    let near_i64_limit = u64::try_from(i64::MAX).expect("i64::MAX fits in u64") - 1;
    let topics = ["expiry/stored-at-u64-max", "expiry/stored-at-near-i64-max"];
    write_retained_files(
        dir.path(),
        vec![
            stored_retained(topics[0], u64::MAX, 10),
            stored_retained(topics[1], near_i64_limit, 10),
        ],
    )
    .await;
    let files: Vec<PathBuf> = topics
        .iter()
        .map(|topic| retained_file(dir.path(), topic))
        .collect();
    assert!(files.iter().all(|file| file.exists()));
    let broker = start_on(dir.path()).await;
    let received = collect_retained(broker.addr).await;
    let removed = wait_for_removal_of(&files, Duration::from_secs(2)).await;
    broker.stop().await;
    assert!(
        received.is_empty(),
        "a retained message with an out of range store time was delivered: {received:?}"
    );
    assert!(
        removed,
        "cleanup left retained files with an out of range store time on disk"
    );
}

#[tokio::test]
async fn remaining_interval_never_exceeds_the_original_for_a_future_store_time() {
    let dir = tempfile::tempdir().expect("temp dir");
    let topic = "expiry/stored-in-the-future";
    let backend = FileBackend::new(dir.path()).await.expect("backend opens");
    backend
        .store_retained_message(topic, stored_retained(topic, unix_now_secs() + 100, 10))
        .await
        .expect("store retained file");
    let read = backend
        .get_retained_message(topic)
        .await
        .expect("read retained file")
        .expect("retained message present");
    backend.shutdown().await.expect("backend shuts down");
    assert_eq!(read.remaining_expiry_interval(), Some(10));
    assert_eq!(
        read.to_publish_packet()
            .properties
            .get_message_expiry_interval(),
        Some(10)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cleanup_continues_past_an_unreadable_retained_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("temp dir");
    let backend = FileBackend::new(dir.path()).await.expect("backend opens");
    let topics: Vec<String> = (0..8).map(|n| format!("expiry/old-{n}")).collect();
    for topic in &topics {
        backend
            .store_retained_message(topic, retained_message(topic, b"old", Some(1), 100))
            .await
            .expect("store expired value");
    }
    let unreadable_topic = "expiry/unreadable";
    backend
        .store_retained_message(
            unreadable_topic,
            retained_message(unreadable_topic, b"old", Some(1), 100),
        )
        .await
        .expect("store unreadable value");
    let unreadable = retained_file(dir.path(), unreadable_topic);
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
        .expect("make file unreadable");
    let cleaned = backend.cleanup_expired().await;
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644))
        .expect("restore file permissions");
    backend.shutdown().await.expect("backend shuts down");
    let left: Vec<&String> = topics
        .iter()
        .filter(|topic| retained_file(dir.path(), topic).exists())
        .collect();
    assert!(
        cleaned.is_ok(),
        "cleanup stopped at the unreadable file: {cleaned:?}"
    );
    assert!(
        left.is_empty(),
        "cleanup left expired retained files: {left:?}"
    );
    assert!(unreadable.exists());
}

#[cfg(unix)]
#[tokio::test]
async fn broker_starts_past_an_unreadable_retained_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("temp dir");
    let readable_topic = "expiry/readable";
    let unreadable_topic = "expiry/unreadable";
    write_retained_files(
        dir.path(),
        vec![
            retained_message(readable_topic, PAYLOAD, None, 0),
            retained_message(unreadable_topic, b"unreadable", None, 0),
        ],
    )
    .await;
    let unreadable = retained_file(dir.path(), unreadable_topic);
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
        .expect("make file unreadable");
    let running = start_on(dir.path()).await;
    let delivered = collect_retained(running.addr).await;
    running.stop().await;
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644))
        .expect("restore file permissions");
    let payloads: Vec<&[u8]> = delivered
        .iter()
        .map(|(payload, _)| payload.as_slice())
        .collect();
    assert_eq!(payloads, vec![PAYLOAD]);
}
