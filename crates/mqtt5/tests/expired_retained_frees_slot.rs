#![cfg(feature = "broker")]
mod common;

use common::{MessageCollector, TestBroker};
use mqtt5::broker::config::{BrokerConfig, StorageBackend, StorageConfig};
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{DynamicStorage, FileBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::time::Duration;
use mqtt5::{MqttClient, PublishOptions, PublishProperties, QoS};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use tokio::time::sleep;

const PAST_ONE_SECOND_EXPIRY: Duration = Duration::from_millis(2200);

fn memory_config(config: BrokerConfig) -> BrokerConfig {
    config
        .with_sys_topics_enabled(false)
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"))
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory))
}

async fn publish_retained(
    broker: &TestBroker,
    client_id: &str,
    topic: &str,
    expiry: Option<u32>,
) -> bool {
    let client = MqttClient::new(client_id);
    client.connect(broker.address()).await.expect("connects");
    let options = PublishOptions {
        qos: QoS::AtLeastOnce,
        retain: true,
        properties: PublishProperties {
            message_expiry_interval: expiry,
            ..PublishProperties::default()
        },
        ..PublishOptions::default()
    };
    let accepted = client
        .publish_with_options(topic, "x", options)
        .await
        .is_ok();
    client.disconnect().await.expect("disconnects");
    accepted
}

async fn retained_received(broker: &TestBroker, client_id: &str, topic: &str) -> usize {
    let client = MqttClient::new(client_id);
    client.connect(broker.address()).await.expect("connects");
    let collector = MessageCollector::new();
    client
        .subscribe(topic, collector.callback())
        .await
        .expect("subscribes");
    collector.wait_for_messages(1, Duration::from_secs(1)).await;
    client.disconnect().await.expect("disconnects");
    collector.count()
}

fn retained_publish(topic: &str, expiry: Option<u32>) -> PublishPacket {
    let mut publish = PublishPacket::new(topic, &b"x"[..], QoS::AtMostOnce);
    publish.retain = true;
    if let Some(seconds) = expiry {
        publish.properties.set_message_expiry_interval(seconds);
    }
    publish
}

async fn open_router(dir: &Path) -> (MessageRouter, Arc<DynamicStorage>) {
    let storage = Arc::new(DynamicStorage::File(
        FileBackend::new(dir).await.expect("file backend opens"),
    ));
    let router = MessageRouter::with_storage(Arc::clone(&storage)).with_retained_limits(1, 0);
    router.initialize().await.expect("router loads storage");
    (router, storage)
}

fn retained_file_stems(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir.join("retained"))
        .expect("retained dir lists")
        .filter_map(|entry| {
            let path = entry.expect("dir entry").path();
            let is_json = path.extension().is_some_and(|ext| ext == "json");
            is_json
                .then(|| path.file_stem()?.to_str().map(str::to_owned))
                .flatten()
        })
        .collect()
}

#[tokio::test]
async fn expired_retained_message_frees_its_slot_for_a_new_topic() {
    let broker = TestBroker::start_with_config(memory_config(
        BrokerConfig::default().with_max_retained_messages(1),
    ))
    .await;
    assert!(publish_retained(&broker, "exp-slot-a", "exp-slot/expiring", Some(1)).await);
    sleep(PAST_ONE_SECOND_EXPIRY).await;
    assert_eq!(
        retained_received(&broker, "exp-slot-check", "exp-slot/expiring").await,
        0,
        "the expired message is no longer delivered"
    );
    assert!(
        publish_retained(&broker, "exp-slot-b", "exp-slot/next", None).await,
        "an expired retained message still holds the only retained slot"
    );
    assert_eq!(
        retained_received(&broker, "exp-slot-sub", "exp-slot/next").await,
        1,
        "the retained message stored in the reclaimed slot reaches a new subscriber"
    );
}

#[tokio::test]
async fn control_live_retained_message_keeps_its_slot() {
    let broker = TestBroker::start_with_config(memory_config(
        BrokerConfig::default().with_max_retained_messages(1),
    ))
    .await;
    assert!(publish_retained(&broker, "live-slot-a", "live-slot/held", Some(60)).await);
    sleep(PAST_ONE_SECOND_EXPIRY).await;
    assert!(
        !publish_retained(&broker, "live-slot-b", "live-slot/next", None).await,
        "a retained message that has not expired keeps the only retained slot"
    );
    assert_eq!(
        retained_received(&broker, "live-slot-sub", "live-slot/held").await,
        1,
        "the live retained message is still delivered"
    );
}

#[tokio::test]
async fn retained_count_excludes_expired_messages() {
    let router = MessageRouter::new();
    router
        .route_message(&retained_publish("count/expiring", Some(1)), None)
        .await;
    router
        .route_message(&retained_publish("count/live", None), None)
        .await;
    assert_eq!(router.retained_count().await, 2);
    sleep(PAST_ONE_SECOND_EXPIRY).await;
    assert_eq!(
        router.retained_count().await,
        1,
        "an expired retained message is still counted"
    );
    assert!(!router.retained_store_full("count/other").await);
}

#[tokio::test]
async fn reclaimed_expired_slot_is_removed_from_file_storage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (router, storage) = open_router(dir.path()).await;
    router
        .route_message(&retained_publish("file-slot/expiring", Some(1)), None)
        .await;
    sleep(PAST_ONE_SECOND_EXPIRY).await;
    router
        .route_message(&retained_publish("file-slot/next", None), None)
        .await;
    assert_eq!(
        router.get_retained_messages("file-slot/next").await.len(),
        1,
        "the new retained message takes the reclaimed slot"
    );
    router.settle_retained_removals().await;
    drop(router);
    storage.shutdown().await.expect("storage shuts down");
    drop(storage);

    let stems = retained_file_stems(dir.path());
    assert_eq!(stems.len(), 1, "retained files left: {stems:?}");
    assert!(
        stems.iter().all(|stem| !stem.contains("expiring")),
        "the expired retained message is still on disk: {stems:?}"
    );

    let (restarted, restarted_storage) = open_router(dir.path()).await;
    assert_eq!(restarted.retained_count().await, 1);
    assert!(
        restarted
            .get_retained_messages("file-slot/expiring")
            .await
            .is_empty(),
        "the expired retained message came back after a restart"
    );
    assert_eq!(
        restarted
            .get_retained_messages("file-slot/next")
            .await
            .len(),
        1
    );
    drop(restarted);
    restarted_storage
        .shutdown()
        .await
        .expect("storage shuts down");
}
