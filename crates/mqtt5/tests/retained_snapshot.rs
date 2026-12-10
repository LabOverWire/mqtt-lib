#![cfg(feature = "broker")]
use mqtt5::broker::router::{MessageRouter, SubscriptionRequest};
use mqtt5::broker::{BrokerConfig, MqttBroker, StorageConfig};
use mqtt5::client::MqttClient;
use mqtt5::packet::publish::PublishPacket;
use mqtt5::time::Duration;
use mqtt5::types::PublishProperties;
use mqtt5::{Message, PublishOptions, QoS, RetainHandling, SubscribeOptions};
use std::sync::Arc;
use tokio::sync::mpsc;

const SENTINEL: &[u8] = b"sentinel";

struct Harness {
    addr: String,
    router: Arc<MessageRouter>,
    shutdown: mqtt5::broker::BrokerShutdownHandle,
    task: tokio::task::JoinHandle<()>,
    dir: tempfile::TempDir,
}

impl Harness {
    async fn start(maximum_qos: u8, seed: &[PublishPacket]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = BrokerConfig::default()
            .with_bind_address(std::net::SocketAddr::from(([127, 0, 0, 1], 0)))
            .with_max_clients(100)
            .with_maximum_qos(maximum_qos)
            .with_storage(
                StorageConfig::new()
                    .with_persistence(false)
                    .with_base_dir(dir.path().to_path_buf()),
            );
        let mut broker = MqttBroker::with_config(config).await.unwrap();
        let router = broker.router();
        for publish in seed {
            router.route_message(publish, None).await;
        }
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
            router,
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

struct Inbox {
    tx: mpsc::UnboundedSender<Message>,
    rx: mpsc::UnboundedReceiver<Message>,
}

impl Inbox {
    fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self { tx, rx }
    }

    async fn subscribe(&self, client: &MqttClient, filter: &str, options: SubscribeOptions) -> QoS {
        let sink = self.tx.clone();
        let (_, granted) = client
            .subscribe_with_options(filter, options, move |msg| {
                sink.send(msg).unwrap();
            })
            .await
            .unwrap();
        granted
    }

    async fn until_sentinel(&mut self, publisher: &MqttClient, topic: &str) -> Vec<Message> {
        publisher.publish(topic, SENTINEL.to_vec()).await.unwrap();
        let mut before = Vec::new();
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), self.rx.recv())
                .await
                .expect("sentinel never arrived")
                .unwrap();
            if msg.payload == SENTINEL {
                return before;
            }
            before.push(msg);
        }
    }
}

fn retained_packet(topic: &str, payload: &'static [u8], qos: QoS) -> PublishPacket {
    let mut publish = PublishPacket::new(topic, payload, qos);
    publish.retain = true;
    if qos != QoS::AtMostOnce {
        publish.packet_id = Some(1);
    }
    publish
}

async fn publish_retained(
    client: &MqttClient,
    topic: &str,
    payload: &[u8],
    qos: QoS,
    expiry: Option<u32>,
) {
    let options = PublishOptions {
        qos,
        retain: true,
        properties: PublishProperties {
            message_expiry_interval: expiry,
            ..Default::default()
        },
        skip_codec: false,
    };
    client
        .publish_with_options(topic, payload.to_vec(), options)
        .await
        .unwrap();
}

struct HeldScan {
    offered: usize,
    release: std::sync::mpsc::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl HeldScan {
    async fn start(router: &Arc<MessageRouter>, client_id: &str, filter: &str) -> Self {
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let router = Arc::clone(router);
        let request = SubscriptionRequest::new(client_id, filter, QoS::AtMostOnce);
        let task = tokio::spawn(async move {
            router
                .subscribe_offering_retained(None, request, move |retained| {
                    entered_tx.send(retained.len()).unwrap();
                    release_rx.recv().unwrap();
                })
                .await
                .unwrap();
        });
        let offered = tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("retained scan never started")
            .unwrap();
        Self {
            offered,
            release,
            task,
        }
    }

    async fn finish(self) {
        self.release.send(()).unwrap();
        self.task.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retained_snapshot_does_not_block_unrelated_publishes() {
    let harness = Harness::start(2, &[retained_packet("bulk/a", b"v", QoS::AtMostOnce)]).await;
    let listener = harness.client("snap-gate-listener").await;
    let mut inbox = Inbox::new();
    inbox
        .subscribe(&listener, "live/x", SubscribeOptions::default())
        .await;
    let publisher = harness.client("snap-gate-publisher").await;

    let scan = HeldScan::start(&harness.router, "snap-gate-scanner", "bulk/#").await;
    publisher.publish("live/x", b"ping".to_vec()).await.unwrap();
    let delivered = tokio::time::timeout(Duration::from_secs(5), inbox.rx.recv()).await;
    let offered = scan.offered;
    scan.finish().await;

    listener.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;

    assert_eq!(offered, 1);
    let delivered = delivered
        .expect("an unrelated publish was held up while a SUBSCRIBE took its retained snapshot")
        .unwrap();
    assert_eq!(delivered.payload, b"ping");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
async fn retained_publish_waiting_on_a_snapshot_does_not_block_unrelated_publishes() {
    let harness = Harness::start(2, &[retained_packet("bulk/a", b"v", QoS::AtMostOnce)]).await;
    let listener = harness.client("snap-convoy-listener").await;
    let mut inbox = Inbox::new();
    inbox
        .subscribe(&listener, "live/x", SubscribeOptions::default())
        .await;
    let publisher = harness.client("snap-convoy-publisher").await;

    let scan = HeldScan::start(&harness.router, "snap-convoy-scanner", "bulk/#").await;
    let router = Arc::clone(&harness.router);
    let retained_publish = tokio::spawn(async move {
        router
            .route_message(&retained_packet("other/r", b"z", QoS::AtMostOnce), None)
            .await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    let router = Arc::clone(&harness.router);
    let subscribe = tokio::spawn(async move {
        router
            .subscribe_as(
                None,
                SubscriptionRequest::new("snap-convoy-other", "x/#", QoS::AtMostOnce),
            )
            .await
            .unwrap()
    });
    tokio::time::sleep(Duration::from_millis(200)).await;

    publisher.publish("live/x", b"ping".to_vec()).await.unwrap();
    let delivered = tokio::time::timeout(Duration::from_secs(5), inbox.rx.recv()).await;
    scan.finish().await;
    retained_publish.await.unwrap();
    subscribe.await.unwrap();
    let retained = harness.router.get_retained_messages("other/r").await;

    listener.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;

    let delivered = delivered
        .expect("a retained publish waiting on a snapshot, plus a queued SUBSCRIBE, held up an unrelated publish")
        .unwrap();
    assert_eq!(delivered.payload, b"ping");
    assert_eq!(retained.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_qos_capped_by_granted_qos() {
    let harness = Harness::start(0, &[retained_packet("cap/t", b"r", QoS::AtLeastOnce)]).await;
    let publisher = harness.client("snap-cap-pub").await;
    let subscriber = harness.client("snap-cap-sub").await;
    let mut inbox = Inbox::new();
    let options = SubscribeOptions {
        qos: QoS::AtLeastOnce,
        ..Default::default()
    };
    let granted = inbox.subscribe(&subscriber, "cap/t", options).await;
    let before = inbox.until_sentinel(&publisher, "cap/t").await;
    subscriber.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;

    assert_eq!(granted, QoS::AtMostOnce);
    assert_eq!(before.len(), 1, "{before:?}");
    assert_eq!(
        before[0].qos,
        QoS::AtMostOnce,
        "retained snapshot sent above the QoS granted in SUBACK"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_subscription_gets_no_retained_snapshot() {
    let harness = Harness::start(2, &[]).await;
    let publisher = harness.client("snap-shared-pub").await;
    publish_retained(&publisher, "sh/t", b"r", QoS::AtMostOnce, None).await;
    let subscriber = harness.client("snap-shared-sub").await;
    let mut inbox = Inbox::new();
    inbox
        .subscribe(&subscriber, "$share/g/sh/t", SubscribeOptions::default())
        .await;
    inbox
        .subscribe(&subscriber, "$share/h/sh/#", SubscribeOptions::default())
        .await;
    let before = inbox.until_sentinel(&publisher, "sh/t").await;
    subscriber.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;

    assert!(
        before.is_empty(),
        "shared subscription got retained: {before:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retain_handling_one_and_two_on_resubscribe() {
    let harness = Harness::start(2, &[]).await;
    let publisher = harness.client("snap-rh-pub").await;
    publish_retained(&publisher, "rh/t", b"r", QoS::AtMostOnce, None).await;
    let subscriber = harness.client("snap-rh-sub").await;
    let mut inbox = Inbox::new();
    let if_new = SubscribeOptions {
        retain_handling: RetainHandling::SendIfNew,
        ..Default::default()
    };
    inbox.subscribe(&subscriber, "rh/#", if_new.clone()).await;
    let new_subscription = inbox.until_sentinel(&publisher, "rh/t").await;
    inbox.subscribe(&subscriber, "rh/#", if_new).await;
    let never = SubscribeOptions {
        retain_handling: RetainHandling::DontSend,
        ..Default::default()
    };
    inbox.subscribe(&subscriber, "rh/+", never).await;
    let repeated_and_never = inbox.until_sentinel(&publisher, "rh/t").await;
    subscriber.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;

    assert_eq!(
        new_subscription.len(),
        1,
        "expected exactly one retained copy for a new subscription: {new_subscription:?}"
    );
    assert!(
        repeated_and_never.is_empty(),
        "a repeated Retain Handling 1 subscription or a Retain Handling 2 one got a retained copy: {repeated_and_never:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleared_and_expired_retained_are_not_snapshotted() {
    let harness = Harness::start(2, &[]).await;
    let publisher = harness.client("snap-clear-pub").await;
    publish_retained(&publisher, "cl/a", b"r", QoS::AtMostOnce, None).await;
    publish_retained(&publisher, "cl/a", b"", QoS::AtMostOnce, None).await;
    publish_retained(&publisher, "cl/b", b"exp", QoS::AtMostOnce, Some(1)).await;
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let subscriber = harness.client("snap-clear-sub").await;
    let mut inbox = Inbox::new();
    inbox
        .subscribe(&subscriber, "cl/#", SubscribeOptions::default())
        .await;
    let before = inbox.until_sentinel(&publisher, "cl/a").await;
    subscriber.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;

    assert!(
        before.is_empty(),
        "cleared or expired retained delivered: {before:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshot_carries_subscription_id_and_downgraded_qos() {
    let harness = Harness::start(2, &[]).await;
    let publisher = harness.client("snap-id-pub").await;
    publish_retained(&publisher, "id/t", b"r", QoS::AtLeastOnce, None).await;
    let subscriber = harness.client("snap-id-sub").await;
    let mut inbox = Inbox::new();
    inbox
        .subscribe(
            &subscriber,
            "id/+",
            SubscribeOptions::default().with_subscription_identifier(7),
        )
        .await;
    let before = inbox.until_sentinel(&publisher, "id/t").await;
    subscriber.disconnect().await.unwrap();
    publisher.disconnect().await.unwrap();
    harness.stop().await;

    assert_eq!(before.len(), 1, "{before:?}");
    assert!(before[0].retain);
    assert_eq!(before[0].qos, QoS::AtMostOnce);
    assert_eq!(before[0].properties.subscription_identifiers, vec![7]);
}
