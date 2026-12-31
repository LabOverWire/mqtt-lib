#![cfg(feature = "broker")]
mod common;

use common::TestBroker;
use mqtt5::broker::config::{BrokerConfig, StorageBackend, StorageConfig};
use mqtt5::types::Message;
use mqtt5::{
    ConnectOptions, Delivery, MqttClient, PublishOptions, PublishOutcome, PublishRejection, QoS,
    WillMessage,
};
use mqtt5_protocol::protocol::v5::reason_codes::ReasonCode;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SETTLE: Duration = Duration::from_millis(500);

fn qos1() -> PublishOptions {
    PublishOptions {
        qos: QoS::AtLeastOnce,
        ..Default::default()
    }
}

async fn watch(
    broker: &TestBroker,
    name: &str,
    filter: &str,
) -> (MqttClient, Arc<Mutex<Vec<String>>>) {
    let client = MqttClient::new(format!("sys-watch-{name}"));
    client.connect(broker.address()).await.unwrap();
    let topics = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&topics);
    client
        .subscribe(filter, move |message: Message| {
            seen.lock().unwrap().push(message.topic);
        })
        .await
        .unwrap();
    (client, topics)
}

fn received(topics: &Mutex<Vec<String>>, topic: &str) -> usize {
    topics
        .lock()
        .unwrap()
        .iter()
        .filter(|t| *t == topic)
        .count()
}

async fn publish_outcome(broker: &TestBroker, topic: &str) -> PublishOutcome {
    let client = MqttClient::new(format!("sys-pub-{}", topic.replace(['/', '$'], "-")));
    client.connect(broker.address()).await.unwrap();
    let handle = client
        .begin_publish(topic, b"hello".to_vec(), qos1())
        .await
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .unwrap();
    client.disconnect().await.unwrap();
    outcome
}

async fn drop_with_will(broker: &TestBroker, name: &str, will: WillMessage, session_expiry: u32) {
    let client = MqttClient::with_options(
        ConnectOptions::new(format!("sys-will-{name}"))
            .with_will(will)
            .with_session_expiry_interval(session_expiry)
            .with_automatic_reconnect(false),
    );
    client.connect(broker.address()).await.unwrap();
    client.disconnect_abnormally().await.unwrap();
}

#[tokio::test]
async fn client_publish_on_sys_topic_is_refused_and_not_delivered() {
    let broker = TestBroker::start().await;
    let (watcher, topics) = watch(&broker, "pub", "$SYS/chat").await;

    let outcome = publish_outcome(&broker, "$SYS/chat").await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(
        outcome,
        PublishOutcome::Rejected(PublishRejection::Refused(ReasonCode::NotAuthorized))
    );
    assert_eq!(received(&topics, "$SYS/chat"), 0);
    watcher.disconnect().await.unwrap();
}

#[tokio::test]
async fn client_publish_on_bare_sys_topic_is_refused() {
    let broker = TestBroker::start().await;
    let outcome = publish_outcome(&broker, "$SYS").await;
    assert_eq!(
        outcome,
        PublishOutcome::Rejected(PublishRejection::Refused(ReasonCode::NotAuthorized))
    );
}

#[tokio::test]
async fn client_publish_on_other_dollar_topic_is_delivered() {
    let broker = TestBroker::start().await;
    let (watcher, topics) = watch(&broker, "other", "$x/chat").await;

    let outcome = publish_outcome(&broker, "$x/chat").await;
    tokio::time::sleep(SETTLE).await;

    assert!(matches!(
        outcome,
        PublishOutcome::Delivered(Delivery::AtLeastOnce { .. })
    ));
    assert_eq!(received(&topics, "$x/chat"), 1);
    watcher.disconnect().await.unwrap();
}

#[tokio::test]
async fn client_publish_on_sys_lookalike_topic_is_delivered() {
    let broker = TestBroker::start().await;
    let (watcher, topics) = watch(&broker, "lookalike", "$SYSX/chat").await;

    let outcome = publish_outcome(&broker, "$SYSX/chat").await;
    tokio::time::sleep(SETTLE).await;

    assert!(matches!(
        outcome,
        PublishOutcome::Delivered(Delivery::AtLeastOnce { .. })
    ));
    assert_eq!(received(&topics, "$SYSX/chat"), 1);
    watcher.disconnect().await.unwrap();
}

#[tokio::test]
async fn will_on_sys_topic_is_neither_delivered_nor_retained() {
    let broker = TestBroker::start().await;
    let (watcher, topics) = watch(&broker, "will", "$SYS/will").await;

    drop_with_will(
        &broker,
        "sys",
        WillMessage::new("$SYS/will", b"gone".to_vec()).with_retain(true),
        0,
    )
    .await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(received(&topics, "$SYS/will"), 0);

    let (late, late_topics) = watch(&broker, "will-late", "$SYS/will").await;
    tokio::time::sleep(SETTLE).await;
    assert_eq!(received(&late_topics, "$SYS/will"), 0);

    watcher.disconnect().await.unwrap();
    late.disconnect().await.unwrap();
}

#[tokio::test]
async fn will_on_other_dollar_topic_is_delivered() {
    let broker = TestBroker::start().await;
    let (watcher, topics) = watch(&broker, "will-other", "$x/will").await;

    drop_with_will(
        &broker,
        "other",
        WillMessage::new("$x/will", b"gone".to_vec()),
        0,
    )
    .await;
    tokio::time::sleep(SETTLE).await;

    assert_eq!(received(&topics, "$x/will"), 1);
    watcher.disconnect().await.unwrap();
}

#[tokio::test]
async fn delayed_will_on_sys_topic_is_not_delivered() {
    let broker = TestBroker::start().await;
    let (watcher, topics) = watch(&broker, "delayed", "$SYS/delayed").await;
    let (control, control_topics) = watch(&broker, "delayed-control", "$x/delayed").await;

    let mut sys_will = WillMessage::new("$SYS/delayed", b"gone".to_vec());
    sys_will.properties.will_delay_interval = Some(1);
    drop_with_will(&broker, "delayed-sys", sys_will, 10).await;

    let mut other_will = WillMessage::new("$x/delayed", b"gone".to_vec());
    other_will.properties.will_delay_interval = Some(1);
    drop_with_will(&broker, "delayed-other", other_will, 10).await;

    tokio::time::sleep(Duration::from_millis(2500)).await;

    assert_eq!(received(&control_topics, "$x/delayed"), 1);
    assert_eq!(received(&topics, "$SYS/delayed"), 0);
    watcher.disconnect().await.unwrap();
    control.disconnect().await.unwrap();
}

async fn broker_allowing_client_sys_publish() -> TestBroker {
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: false,
            ..Default::default()
        })
        .with_allow_client_sys_publish(true);
    TestBroker::start_with_config(config).await
}

#[tokio::test]
async fn allowed_client_publish_on_sys_topic_is_delivered() {
    let broker = broker_allowing_client_sys_publish().await;
    let (watcher, topics) = watch(&broker, "allowed", "$SYS/app/status").await;

    let outcome = publish_outcome(&broker, "$SYS/app/status").await;
    tokio::time::sleep(SETTLE).await;

    assert!(matches!(
        outcome,
        PublishOutcome::Delivered(Delivery::AtLeastOnce { .. })
    ));
    assert_eq!(received(&topics, "$SYS/app/status"), 1);
    watcher.disconnect().await.unwrap();
}

#[tokio::test]
async fn allowed_wills_on_sys_topic_are_delivered() {
    let broker = broker_allowing_client_sys_publish().await;
    let (watcher, topics) = watch(&broker, "allowed-will", "$SYS/app/+").await;

    drop_with_will(
        &broker,
        "allowed-now",
        WillMessage::new("$SYS/app/now", b"gone".to_vec()),
        0,
    )
    .await;
    let mut delayed = WillMessage::new("$SYS/app/later", b"gone".to_vec());
    delayed.properties.will_delay_interval = Some(1);
    drop_with_will(&broker, "allowed-later", delayed, 10).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;

    assert_eq!(received(&topics, "$SYS/app/now"), 1);
    assert_eq!(received(&topics, "$SYS/app/later"), 1);
    watcher.disconnect().await.unwrap();
}

#[test]
fn config_file_key_allows_client_sys_publish_and_defaults_to_refusing() {
    let defaults: BrokerConfig = serde_json::from_str("{}").unwrap();
    assert!(!defaults.allow_client_sys_publish);
    let allowed: BrokerConfig =
        serde_json::from_str(r#"{"allow_client_sys_publish": true}"#).unwrap();
    assert!(allowed.allow_client_sys_publish);
}
