#![cfg(feature = "broker")]

use mqtt5::broker::config::{BrokerConfig, StorageBackend as StorageKind, StorageConfig};
use mqtt5::broker::{BrokerShutdownHandle, FileBackend, MqttBroker, StorageBackend};
use mqtt5::error::Result;
use mqtt5::{MqttClient, PublishOptions, QoS};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

const PAYLOAD: &str = "kept";
const SYS_VERSION_TOPIC: &str = "$SYS/broker/version";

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

async fn start_on(dir: &Path, sys_topics: bool) -> RunningBroker {
    let config = BrokerConfig::default()
        .with_sys_topics_enabled(sys_topics)
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"))
        .with_storage(
            StorageConfig::new()
                .with_backend(StorageKind::File)
                .with_base_dir(dir.to_path_buf()),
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

async fn publish_retained(addr: SocketAddr, topics: &[&str]) {
    let client = MqttClient::new("dollar-writer");
    client
        .connect(&format!("mqtt://{addr}"))
        .await
        .expect("writer connects");
    for topic in topics {
        client
            .publish_with_options(
                *topic,
                PAYLOAD.as_bytes().to_vec(),
                PublishOptions {
                    qos: QoS::AtLeastOnce,
                    retain: true,
                    ..Default::default()
                },
            )
            .await
            .expect("publish");
    }
    client.disconnect().await.expect("writer disconnects");
}

async fn retained_for(addr: SocketAddr, filter: &str) -> Vec<(String, String)> {
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    let client = MqttClient::new(format!(
        "dollar-reader-{}",
        filter.replace(['/', '#', '+', '$'], "-")
    ));
    client
        .connect(&format!("mqtt://{addr}"))
        .await
        .expect("reader connects");
    client
        .subscribe(filter, move |message| {
            sink.lock().expect("lock").push((
                message.topic.clone(),
                String::from_utf8_lossy(&message.payload).into_owned(),
            ));
        })
        .await
        .expect("subscribe");
    tokio::time::sleep(Duration::from_millis(500)).await;
    client.disconnect().await.expect("reader disconnects");
    let mut snapshot = received.lock().expect("lock").clone();
    snapshot.sort();
    snapshot
}

fn kept(topic: &str) -> Vec<(String, String)> {
    vec![(topic.to_string(), PAYLOAD.to_string())]
}

async fn restarted_with(topics: &[&str]) -> (tempfile::TempDir, RunningBroker) {
    let dir = tempfile::tempdir().expect("temp dir");
    let first = start_on(dir.path(), false).await;
    publish_retained(first.addr, topics).await;
    for topic in topics {
        assert_eq!(
            retained_for(first.addr, topic).await,
            kept(topic),
            "{topic} before the restart"
        );
    }
    first.stop().await;
    let second = start_on(dir.path(), false).await;
    (dir, second)
}

#[tokio::test]
async fn dollar_retained_message_survives_a_restart() {
    let (dir, broker) = restarted_with(&["$app/state"]).await;
    let exact = retained_for(broker.addr, "$app/state").await;
    let wildcard = retained_for(broker.addr, "$app/#").await;
    broker.stop().await;
    drop(dir);
    assert_eq!(
        exact,
        kept("$app/state"),
        "exact subscriber after the restart"
    );
    assert_eq!(
        wildcard,
        kept("$app/state"),
        "$app/# subscriber after the restart"
    );
}

#[tokio::test]
async fn control_plain_retained_message_survives_a_restart() {
    let (dir, broker) = restarted_with(&["app/state"]).await;
    let exact = retained_for(broker.addr, "app/state").await;
    broker.stop().await;
    drop(dir);
    assert_eq!(exact, kept("app/state"));
}

#[tokio::test]
async fn hash_subscriber_does_not_get_dollar_retained_after_a_restart() {
    let (dir, broker) = restarted_with(&["$app/state", "app/state"]).await;
    let all = retained_for(broker.addr, "#").await;
    let dollar = retained_for(broker.addr, "$app/#").await;
    broker.stop().await;
    drop(dir);
    assert_eq!(all, kept("app/state"), "# must not match $app/state");
    assert_eq!(dollar, kept("$app/state"), "$app/state is loaded");
}

#[tokio::test]
async fn sys_retained_messages_from_an_earlier_run_are_not_served() {
    let dir = tempfile::tempdir().expect("temp dir");
    let first = start_on(dir.path(), true).await;
    let served = retained_for(first.addr, SYS_VERSION_TOPIC).await;
    first.stop().await;
    assert_eq!(
        served.len(),
        1,
        "the first run publishes {SYS_VERSION_TOPIC}"
    );

    let backend = FileBackend::new(dir.path()).await.expect("storage opens");
    let on_disk = backend
        .get_retained_message(SYS_VERSION_TOPIC)
        .await
        .expect("storage reads");
    backend.shutdown().await.expect("storage shuts down");
    drop(backend);
    assert!(
        on_disk.is_some(),
        "the first run persisted {SYS_VERSION_TOPIC}"
    );

    let second = start_on(dir.path(), false).await;
    let stale = retained_for(second.addr, "$SYS/#").await;
    second.stop().await;
    assert_eq!(stale, Vec::new(), "no $SYS value from the earlier run");
}
