#![cfg(feature = "broker")]
use mqtt5::broker::config::EchoSuppressionConfig;
use mqtt5::broker::events::{BrokerEventHandler, RetainedSetEvent};
use mqtt5::broker::{BrokerConfig, MqttBroker, StorageConfig};
use mqtt5::client::MqttClient;
use mqtt5::time::Duration;
use mqtt5::types::PublishProperties;
use mqtt5::{PublishOptions, QoS};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

const SENTINEL: &[u8] = b"sentinel";

#[derive(Default)]
struct RetainedGate {
    armed: AtomicBool,
    entered: Notify,
    release: Notify,
}

impl RetainedGate {
    fn arm(&self) {
        self.armed.store(true, Ordering::SeqCst);
    }

    async fn wait_entered(&self) {
        tokio::time::timeout(Duration::from_secs(5), self.entered.notified())
            .await
            .expect("retained publish never reached the gate");
    }

    fn open(&self) {
        self.release.notify_one();
    }
}

impl BrokerEventHandler for RetainedGate {
    fn on_retained_set<'a>(
        &'a self,
        event: RetainedSetEvent,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if !event.topic.starts_with("$SYS") && self.armed.swap(false, Ordering::SeqCst) {
                self.entered.notify_one();
                self.release.notified().await;
            }
        })
    }
}

struct Harness {
    addr: String,
    gate: Arc<RetainedGate>,
    shutdown: mqtt5::broker::BrokerShutdownHandle,
    task: tokio::task::JoinHandle<()>,
    dir: tempfile::TempDir,
}

impl Harness {
    async fn start(persist: bool, echo_suppression: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(RetainedGate::default());
        let config = BrokerConfig::default()
            .with_bind_address(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            .with_max_clients(100)
            .with_event_handler(Arc::clone(&gate) as Arc<dyn BrokerEventHandler>)
            .with_echo_suppression(EchoSuppressionConfig::new().with_enabled(echo_suppression))
            .with_storage(
                StorageConfig::new()
                    .with_persistence(persist)
                    .with_base_dir(dir.path().to_path_buf()),
            );
        let mut broker = MqttBroker::with_config(config).await.unwrap();
        let addr = format!("mqtt://{}", broker.local_addr().unwrap());
        let mut ready = broker.ready_receiver();
        let shutdown = broker.shutdown_handle();
        let task = tokio::spawn(async move {
            let outcome = broker.run().await;
            assert!(outcome.is_ok(), "broker run failed: {outcome:?}");
        });
        while !*ready.borrow_and_update() {
            ready.changed().await.unwrap();
        }
        Self {
            addr,
            gate,
            shutdown,
            task,
            dir,
        }
    }

    async fn client(&self, id: &str) -> MqttClient {
        let client = MqttClient::new(id);
        client.connect(&self.addr).await.unwrap();
        client
    }

    async fn stop(self) {
        self.shutdown.shutdown();
        self.task.await.unwrap();
        drop(self.dir);
    }
}

type Deliveries = Arc<Mutex<Vec<(Vec<u8>, bool)>>>;

async fn subscribe_recording(client: &MqttClient, filter: &str, deliveries: &Deliveries) {
    let sink = Arc::clone(deliveries);
    client
        .subscribe(filter, move |msg| {
            sink.lock().unwrap().push((msg.payload.clone(), msg.retain));
        })
        .await
        .unwrap();
}

async fn until_sentinel(deliveries: &Deliveries) -> Vec<(Vec<u8>, bool)> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        {
            let seen = deliveries.lock().unwrap();
            if let Some(pos) = seen.iter().position(|(payload, _)| payload == SENTINEL) {
                return seen[..pos].to_vec();
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "sentinel never arrived; got {:?}",
            deliveries.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn publish_retained(client: &MqttClient, topic: &str, payload: &[u8], origin: Option<&str>) {
    let options = PublishOptions {
        qos: QoS::AtMostOnce,
        retain: true,
        properties: PublishProperties {
            user_properties: origin
                .map(|id| vec![("x-origin-client-id".to_string(), id.to_string())])
                .unwrap_or_default(),
            ..Default::default()
        },
        skip_codec: false,
    };
    client
        .publish_with_options(topic, payload.to_vec(), options)
        .await
        .unwrap();
}

async fn retained_deliveries(persist: bool, wildcard: bool, subscribe_mid_publish: bool) -> usize {
    let harness = Harness::start(persist, false).await;
    let publisher = harness.client("once-pub").await;
    let witness_deliveries: Deliveries = Arc::default();
    let witness = harness.client("once-witness").await;
    subscribe_recording(&witness, "sensors/a/temp", &witness_deliveries).await;

    if subscribe_mid_publish {
        harness.gate.arm();
    }
    publish_retained(&publisher, "sensors/a/temp", b"r", None).await;
    if subscribe_mid_publish {
        harness.gate.wait_entered().await;
    } else {
        publisher
            .publish("sensors/a/temp", SENTINEL.to_vec())
            .await
            .unwrap();
        until_sentinel(&witness_deliveries).await;
    }

    let deliveries: Deliveries = Arc::default();
    let subscriber = harness.client("once-sub").await;
    let filter = if wildcard {
        "sensors/#"
    } else {
        "sensors/a/temp"
    };
    subscribe_recording(&subscriber, filter, &deliveries).await;
    harness.gate.open();
    publisher
        .publish("sensors/a/temp", SENTINEL.to_vec())
        .await
        .unwrap();
    let seen = until_sentinel(&deliveries).await;

    subscriber.disconnect().await.unwrap();
    witness.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;
    assert!(
        seen.iter().all(|(payload, _)| payload == b"r"),
        "unexpected deliveries {seen:?}"
    );
    seen.len()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_once_in_memory_subscribe_mid_publish() {
    assert_eq!(retained_deliveries(false, true, true).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_once_with_persistence_exact_filter() {
    assert_eq!(retained_deliveries(true, false, true).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_once_with_persistence_wildcard_filter() {
    assert_eq!(retained_deliveries(true, true, true).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_once_with_persistence_after_settling_control() {
    assert_eq!(retained_deliveries(true, true, false).await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_subscribe_keeps_retained_publish_in_flight() {
    let harness = Harness::start(true, false).await;
    let publisher = harness.client("replace-pub").await;
    let subscriber = harness.client("replace-sub").await;
    let deliveries: Deliveries = Arc::default();
    subscribe_recording(&subscriber, "sensors/a/temp", &deliveries).await;

    harness.gate.arm();
    publish_retained(&publisher, "sensors/a/temp", b"v1", None).await;
    harness.gate.wait_entered().await;
    let second_callback: Deliveries = Arc::default();
    subscribe_recording(&subscriber, "sensors/a/temp", &second_callback).await;
    harness.gate.open();
    publish_retained(&publisher, "sensors/a/temp", b"v2", None).await;
    publisher
        .publish("sensors/a/temp", SENTINEL.to_vec())
        .await
        .unwrap();
    let seen = until_sentinel(&deliveries).await;

    subscriber.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;
    let live: Vec<&[u8]> = seen
        .iter()
        .filter(|(_, retain)| !retain)
        .map(|(payload, _)| payload.as_slice())
        .collect();
    assert_eq!(
        live,
        vec![&b"v1"[..], &b"v2"[..]],
        "a subscriber subscribed the whole time lost a live publish: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|(payload, retain)| *retain && payload == b"v1"),
        "the replacing SUBSCRIBE with Retain Handling 0 got no retained copy: {seen:?}"
    );
    assert_eq!(
        seen.last().map(|(payload, _)| payload.as_slice()),
        Some(&b"v2"[..])
    );
}

async fn update_during_subscribe(echo_suppression: bool) -> Vec<(Vec<u8>, bool)> {
    let harness = Harness::start(true, echo_suppression).await;
    let publisher = harness.client("update-pub").await;
    let witness_deliveries: Deliveries = Arc::default();
    let witness = harness.client("update-witness").await;
    subscribe_recording(&witness, "sensors/a/temp", &witness_deliveries).await;
    publish_retained(&publisher, "sensors/a/temp", b"p1", None).await;
    publisher
        .publish("sensors/a/temp", SENTINEL.to_vec())
        .await
        .unwrap();
    until_sentinel(&witness_deliveries).await;

    harness.gate.arm();
    publish_retained(&publisher, "sensors/a/temp", b"p2", Some("update-sub")).await;
    harness.gate.wait_entered().await;
    let deliveries: Deliveries = Arc::default();
    let subscriber = harness.client("update-sub").await;
    subscribe_recording(&subscriber, "sensors/a/temp", &deliveries).await;
    harness.gate.open();
    publisher
        .publish("sensors/a/temp", SENTINEL.to_vec())
        .await
        .unwrap();
    let seen = until_sentinel(&deliveries).await;

    subscriber.disconnect().await.unwrap();
    witness.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;
    seen
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_update_during_subscribe_reaches_new_subscriber_retained() {
    let seen = update_during_subscribe(false).await;
    assert!(
        seen.iter().any(|(_, retain)| *retain),
        "new subscriber got no copy with RETAIN=1: {seen:?}"
    );
    assert_eq!(
        seen.last().map(|(payload, _)| payload.as_slice()),
        Some(&b"p2"[..]),
        "new subscriber was left on a stale value: {seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_update_during_subscribe_survives_echo_suppression() {
    let seen = update_during_subscribe(true).await;
    assert!(
        seen.iter().any(|(_, retain)| *retain),
        "new subscriber got no copy with RETAIN=1 when the live copy was suppressed: {seen:?}"
    );
}

async fn concurrent_update_rounds(echo_suppression: bool, exactly_once: bool) {
    let harness = Harness::start(true, echo_suppression).await;
    let publisher = harness.client("race-pub").await;
    let witness_deliveries: Deliveries = Arc::default();
    let witness = harness.client("race-witness").await;
    subscribe_recording(&witness, "sensors/a/temp", &witness_deliveries).await;
    publish_retained(&publisher, "sensors/a/temp", b"p-initial", None).await;
    publisher
        .publish("sensors/a/temp", SENTINEL.to_vec())
        .await
        .unwrap();
    until_sentinel(&witness_deliveries).await;
    for round in 0..20 {
        let subscriber_id = format!("race-sub-{round}");
        let payload = format!("p-{round}").into_bytes();
        let deliveries: Deliveries = Arc::default();
        let subscriber = harness.client(&subscriber_id).await;
        let origin = echo_suppression.then_some(subscriber_id.as_str());
        tokio::join!(
            subscribe_recording(&subscriber, "sensors/a/temp", &deliveries),
            publish_retained(&publisher, "sensors/a/temp", &payload, origin),
        );
        publisher
            .publish("sensors/a/temp", SENTINEL.to_vec())
            .await
            .unwrap();
        let seen = until_sentinel(&deliveries).await;
        subscriber.disconnect().await.unwrap();
        assert!(
            seen.iter().any(|(_, retain)| *retain),
            "round {round}: new subscriber got no copy with RETAIN=1: {seen:?}"
        );
        if exactly_once {
            let mut payloads: Vec<&[u8]> = seen.iter().map(|(p, _)| p.as_slice()).collect();
            payloads.dedup();
            assert_eq!(
                payloads.len(),
                seen.len(),
                "round {round}: a retained message reached the new subscriber twice: {seen:?}"
            );
        }
        if !echo_suppression {
            assert_eq!(
                seen.last().map(|(payload, _)| payload.as_slice()),
                Some(payload.as_slice()),
                "round {round}: new subscriber was left on a stale value: {seen:?}"
            );
        }
    }
    witness.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retained_once_when_publish_races_subscribe() {
    concurrent_update_rounds(false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retained_update_racing_subscribe_keeps_retained_copy() {
    concurrent_update_rounds(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retained_update_racing_subscribe_keeps_retained_copy_with_echo_suppression() {
    concurrent_update_rounds(true, false).await;
}
