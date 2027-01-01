#![cfg(feature = "broker")]

use mqtt5::broker::auth::{AuthProvider, AuthResult, EnhancedAuthResult, Identity};
use mqtt5::broker::config::{RoleMergeMode, StorageBackend, StorageConfig};
use mqtt5::broker::events::{
    BrokerEventHandler, ClientPublishEvent, ClientPublishRefusedEvent, PublishAction,
};
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::error::Result;
use mqtt5::packet::connect::ConnectPacket;
use mqtt5::types::{ConnectOptions, ProtocolVersion, PublishProperties};
use mqtt5::{MqttClient, PublishOptions, PublishOutcome, PublishRejection, QoS, WillMessage};
use mqtt5_protocol::protocol::v5::reason_codes::ReasonCode;
use std::collections::HashSet;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex};

const EVENT_TIMEOUT: Duration = Duration::from_secs(5);
const SETTLE: Duration = Duration::from_millis(500);
const SLOW_HANDLER: Duration = Duration::from_millis(1000);
const SLOW_HANDLER_FLOOR: Duration = Duration::from_millis(900);

struct DenyTopics;

impl AuthProvider for DenyTopics {
    fn authenticate<'a>(
        &'a self,
        connect: &'a ConnectPacket,
        client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResult>> + Send + 'a>> {
        let user = format!("user-{}-{}", connect.client_id, client_addr.ip());
        Box::pin(async move { Ok(AuthResult::success_with_user(user)) })
    }

    fn authorize_publish<'a>(
        &'a self,
        identity: Identity<'a>,
        topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        let allowed = !topic.starts_with("denied/") && !identity.client_id.is_empty();
        Box::pin(async move { allowed })
    }

    fn authorize_subscribe<'a>(
        &'a self,
        identity: Identity<'a>,
        topic_filter: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        let allowed = !identity.client_id.is_empty() && !topic_filter.is_empty();
        Box::pin(async move { allowed })
    }

    fn supports_enhanced_auth(&self) -> bool {
        true
    }

    fn authenticate_enhanced<'a>(
        &'a self,
        auth_method: &'a str,
        auth_data: Option<&'a [u8]>,
        client_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        let roles: HashSet<String> = auth_data
            .map(String::from_utf8_lossy)
            .map(|data| data.split(',').map(str::to_string).collect())
            .unwrap_or_default();
        let result = EnhancedAuthResult::success_with_user_and_roles(
            auth_method,
            format!("user-{client_id}"),
            roles,
            RoleMergeMode::Replace,
        );
        Box::pin(async move { Ok(result) })
    }
}

struct Recorder {
    refused: mpsc::Sender<ClientPublishRefusedEvent>,
    published: mpsc::Sender<ClientPublishEvent>,
}

impl BrokerEventHandler for Recorder {
    fn on_client_publish<'a>(
        &'a self,
        event: ClientPublishEvent,
    ) -> Pin<Box<dyn Future<Output = PublishAction> + Send + 'a>> {
        Box::pin(async move {
            self.published.send(event).await.unwrap();
            PublishAction::Continue
        })
    }

    fn on_publish_refused<'a>(
        &'a self,
        event: ClientPublishRefusedEvent,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if event.topic.starts_with("denied/slow") {
                tokio::time::sleep(SLOW_HANDLER).await;
            }
            self.refused.send(event).await.unwrap();
        })
    }
}

struct Broker {
    address: String,
    refused: Mutex<mpsc::Receiver<ClientPublishRefusedEvent>>,
    published: Mutex<mpsc::Receiver<ClientPublishEvent>>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Broker {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl Broker {
    async fn start() -> Self {
        let (refused_tx, refused) = mpsc::channel(16);
        let (published_tx, published) = mpsc::channel(16);
        let config = BrokerConfig::default()
            .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
            .with_storage(StorageConfig {
                backend: StorageBackend::Memory,
                enable_persistence: true,
                ..Default::default()
            })
            .with_event_handler(Arc::new(Recorder {
                refused: refused_tx,
                published: published_tx,
            }));
        let mut broker = MqttBroker::with_config(config)
            .await
            .unwrap()
            .with_auth_provider(Arc::new(DenyTopics));
        let address = format!("mqtt://{}", broker.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let _ = broker.run().await;
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        Self {
            address,
            refused: Mutex::new(refused),
            published: Mutex::new(published),
            handle,
        }
    }

    async fn next_refused(&self) -> ClientPublishRefusedEvent {
        tokio::time::timeout(EVENT_TIMEOUT, self.refused.lock().await.recv())
            .await
            .expect("no on_publish_refused event")
            .unwrap()
    }

    async fn next_published(&self) -> ClientPublishEvent {
        tokio::time::timeout(EVENT_TIMEOUT, self.published.lock().await.recv())
            .await
            .expect("no on_client_publish event")
            .unwrap()
    }

    async fn no_refused(&self) -> bool {
        tokio::time::sleep(SETTLE).await;
        self.refused.lock().await.try_recv().is_err()
    }

    async fn client(&self, options: ConnectOptions) -> MqttClient {
        let client = MqttClient::with_options(options.with_automatic_reconnect(false));
        client.connect(&self.address).await.unwrap();
        client
    }
}

fn at(qos: QoS) -> PublishOptions {
    PublishOptions {
        qos,
        ..Default::default()
    }
}

async fn outcome(client: &MqttClient, topic: &str, options: PublishOptions) -> PublishOutcome {
    let handle = client
        .begin_publish(topic, b"request".to_vec(), options)
        .await
        .unwrap();
    tokio::time::timeout(EVENT_TIMEOUT, handle).await.unwrap()
}

async fn drop_with_will(broker: &Broker, client_id: &str, will: WillMessage, session_expiry: u32) {
    let client = broker
        .client(
            ConnectOptions::new(client_id)
                .with_will(will)
                .with_session_expiry_interval(session_expiry),
        )
        .await;
    client.disconnect_abnormally().await.unwrap();
}

#[tokio::test]
async fn refused_qos0_publish_fires_on_publish_refused() {
    let broker = Broker::start().await;
    let client = broker.client(ConnectOptions::new("refused-qos0")).await;
    client
        .publish_with_options("denied/qos0", b"request".to_vec(), at(QoS::AtMostOnce))
        .await
        .unwrap();

    let event = broker.next_refused().await;
    assert!(broker.no_refused().await);
    assert_eq!(&*event.client_id, "refused-qos0");
    assert_eq!(&*event.topic, "denied/qos0");
    assert_eq!(event.qos, QoS::AtMostOnce);
    assert_eq!(event.reason_code, ReasonCode::NotAuthorized);
    assert_eq!(&event.payload[..], b"request");
    assert!(!event.is_will);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn refused_qos1_publish_fires_on_publish_refused_and_is_still_refused() {
    let broker = Broker::start().await;
    let client = broker.client(ConnectOptions::new("refused-qos1")).await;

    let result = outcome(&client, "denied/qos1", at(QoS::AtLeastOnce)).await;
    assert_eq!(
        result,
        PublishOutcome::Rejected(PublishRejection::Refused(ReasonCode::NotAuthorized))
    );
    let event = broker.next_refused().await;
    assert!(broker.no_refused().await);
    assert_eq!(&*event.topic, "denied/qos1");
    assert_eq!(event.qos, QoS::AtLeastOnce);
    assert_eq!(
        event.user_id.as_deref(),
        Some("user-refused-qos1-127.0.0.1")
    );
    assert!(!event.is_will);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn refused_qos2_publish_fires_on_publish_refused_and_is_still_refused() {
    let broker = Broker::start().await;
    let client = broker.client(ConnectOptions::new("refused-qos2")).await;

    let result = outcome(&client, "denied/qos2", at(QoS::ExactlyOnce)).await;
    assert_eq!(
        result,
        PublishOutcome::Rejected(PublishRejection::Refused(ReasonCode::NotAuthorized))
    );
    let event = broker.next_refused().await;
    assert!(broker.no_refused().await);
    assert_eq!(&*event.topic, "denied/qos2");
    assert_eq!(event.qos, QoS::ExactlyOnce);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn refused_mqtt311_publish_fires_on_publish_refused_before_the_close() {
    let broker = Broker::start().await;
    let client = broker
        .client(ConnectOptions::new("refused-v311").with_protocol_version(ProtocolVersion::V311))
        .await;
    let published = Instant::now();
    let handle = client
        .begin_publish(
            "denied/slow-v311",
            b"request".to_vec(),
            at(QoS::AtLeastOnce),
        )
        .await
        .unwrap();

    tokio::time::sleep(SLOW_HANDLER / 2).await;
    assert!(client.is_connected().await);
    let event = broker.next_refused().await;
    assert_eq!(&*event.client_id, "refused-v311");
    assert_eq!(&*event.topic, "denied/slow-v311");
    assert_eq!(event.qos, QoS::AtLeastOnce);
    let closed = tokio::time::timeout(EVENT_TIMEOUT, async {
        while client.is_connected().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(closed.is_ok());
    assert!(published.elapsed() >= SLOW_HANDLER_FLOOR);
    assert!(broker.no_refused().await);
    drop(handle);
}

#[tokio::test]
async fn slow_refused_handler_delays_the_not_authorized_puback() {
    let broker = Broker::start().await;
    let client = broker.client(ConnectOptions::new("refused-slow")).await;
    let published = Instant::now();

    let result = outcome(&client, "denied/slow-qos1", at(QoS::AtLeastOnce)).await;
    let acknowledged = published.elapsed();
    assert_eq!(
        result,
        PublishOutcome::Rejected(PublishRejection::Refused(ReasonCode::NotAuthorized))
    );
    assert!(acknowledged >= SLOW_HANDLER_FLOOR);
    let event = broker.next_refused().await;
    assert_eq!(&*event.topic, "denied/slow-qos1");
    assert!(broker.no_refused().await);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn refused_request_carries_response_topic_correlation_data_roles_and_user_properties() {
    let broker = Broker::start().await;
    let client = broker
        .client(
            ConnectOptions::new("refused-request")
                .with_authentication_method("TEST")
                .with_authentication_data("writer,auditor"),
        )
        .await;
    let options = PublishOptions {
        qos: QoS::AtLeastOnce,
        properties: PublishProperties {
            response_topic: Some("resp/refused-request".to_string()),
            correlation_data: Some(b"corr-7".to_vec()),
            user_properties: vec![
                ("trace".to_string(), "abc".to_string()),
                ("x-mqtt-client-id".to_string(), "forged".to_string()),
            ],
            ..Default::default()
        },
        ..Default::default()
    };

    let result = outcome(&client, "denied/request", options).await;
    assert_eq!(
        result,
        PublishOutcome::Rejected(PublishRejection::Refused(ReasonCode::NotAuthorized))
    );
    let event = broker.next_refused().await;
    assert!(broker.no_refused().await);
    assert_eq!(
        event.response_topic.as_deref(),
        Some("resp/refused-request")
    );
    assert_eq!(event.correlation_data.as_deref(), Some(&b"corr-7"[..]));
    let mut roles = event.roles.to_vec();
    roles.sort();
    assert_eq!(roles, ["auditor".to_string(), "writer".to_string()]);
    assert_eq!(event.user_id.as_deref(), Some("user-refused-request"));
    assert_eq!(event.identity().roles, &*event.roles);
    assert!(event
        .user_properties
        .contains(&("trace".to_string(), "abc".to_string())));
    let client_ids: Vec<&str> = event
        .user_properties
        .iter()
        .filter(|(key, _)| key == "x-mqtt-client-id")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(client_ids, ["refused-request"]);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn refused_sys_topic_publish_fires_on_publish_refused() {
    let broker = Broker::start().await;
    let client = broker.client(ConnectOptions::new("refused-sys")).await;

    let result = outcome(&client, "$SYS/chat", at(QoS::AtLeastOnce)).await;
    assert_eq!(
        result,
        PublishOutcome::Rejected(PublishRejection::Refused(ReasonCode::NotAuthorized))
    );
    let event = broker.next_refused().await;
    assert!(broker.no_refused().await);
    assert_eq!(&*event.topic, "$SYS/chat");
    assert_eq!(event.reason_code, ReasonCode::NotAuthorized);
    assert!(!event.is_will);
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn refused_will_fires_on_publish_refused_as_a_will() {
    let broker = Broker::start().await;
    let mut will = WillMessage::new("denied/will", b"gone".to_vec());
    will.properties.response_topic = Some("resp/will".to_string());
    drop_with_will(&broker, "refused-will", will, 0).await;

    let event = broker.next_refused().await;
    assert!(broker.no_refused().await);
    assert_eq!(&*event.client_id, "refused-will");
    assert_eq!(&*event.topic, "denied/will");
    assert_eq!(&event.payload[..], b"gone");
    assert_eq!(event.response_topic.as_deref(), Some("resp/will"));
    assert!(event.is_will);
}

#[tokio::test]
async fn refused_sys_topic_will_fires_on_publish_refused_as_a_will() {
    let broker = Broker::start().await;
    drop_with_will(
        &broker,
        "refused-sys-will",
        WillMessage::new("$SYS/will", b"gone".to_vec()),
        0,
    )
    .await;

    let event = broker.next_refused().await;
    assert!(broker.no_refused().await);
    assert_eq!(&*event.topic, "$SYS/will");
    assert!(event.is_will);
}

#[tokio::test]
async fn refused_delayed_will_fires_on_publish_refused_as_a_will() {
    let broker = Broker::start().await;
    let mut will = WillMessage::new("denied/delayed", b"gone".to_vec());
    will.properties.will_delay_interval = Some(1);
    let dropped = Instant::now();
    drop_with_will(&broker, "refused-delayed", will, 10).await;

    let event = broker.next_refused().await;
    assert!(broker.no_refused().await);
    assert!(dropped.elapsed() >= Duration::from_millis(900));
    assert_eq!(&*event.client_id, "refused-delayed");
    assert_eq!(&*event.topic, "denied/delayed");
    assert!(event.is_will);
}

#[tokio::test]
async fn authorized_publish_fires_on_client_publish_and_not_on_publish_refused() {
    let broker = Broker::start().await;
    let client = broker.client(ConnectOptions::new("authorized")).await;

    let result = outcome(&client, "allowed/topic", at(QoS::AtLeastOnce)).await;
    assert!(matches!(result, PublishOutcome::Delivered(_)));
    let event = broker.next_published().await;
    assert_eq!(&*event.topic, "allowed/topic");
    assert!(broker.no_refused().await);
    client.disconnect().await.unwrap();
}
