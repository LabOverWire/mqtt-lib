#![cfg(feature = "broker")]
mod common;

use bytes::Bytes;
use common::{MessageCollector, TestBroker};
use mqtt5::broker::config::{BrokerConfig, StorageBackend, StorageConfig};
use mqtt5::broker::events::{BrokerEventHandler, ClientPublishEvent, PublishAction};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::time::Duration;
use mqtt5::{MqttClient, PublishOptions, PublishResult, QoS};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

struct RebuildPublish {
    routed_qos: Option<QoS>,
}

impl BrokerEventHandler for RebuildPublish {
    fn on_client_publish<'a>(
        &'a self,
        event: ClientPublishEvent,
    ) -> Pin<Box<dyn Future<Output = PublishAction> + Send + 'a>> {
        let qos = self.routed_qos.unwrap_or(event.qos);
        Box::pin(async move {
            PublishAction::Transform(PublishPacket::new(
                event.topic.to_string(),
                Bytes::from_static(b"transformed"),
                qos,
            ))
        })
    }
}

async fn publish_through_transform(sent_qos: QoS, routed_qos: Option<QoS>) {
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"))
        .with_storage(StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: true,
            ..Default::default()
        })
        .with_event_handler(Arc::new(RebuildPublish { routed_qos }));
    let broker = TestBroker::start_with_config(config).await;

    let collector = MessageCollector::new();
    let subscriber = MqttClient::new(common::test_client_id("transform-sub"));
    subscriber
        .connect(broker.address())
        .await
        .expect("subscriber connects");
    subscriber
        .subscribe("transform/+", collector.callback())
        .await
        .expect("subscribe");

    let publisher = MqttClient::new(common::test_client_id("transform-pub"));
    publisher
        .connect(broker.address())
        .await
        .expect("publisher connects");
    for index in 0..3 {
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            publisher.publish_with_options(
                format!("transform/{index}"),
                b"original".to_vec(),
                PublishOptions {
                    qos: sent_qos,
                    ..Default::default()
                },
            ),
        )
        .await
        .expect("publish returns")
        .expect("publish accepted");
        assert!(
            matches!(result, PublishResult::Sent(_)),
            "publish {index} was not acknowledged on the live connection: {result:?}"
        );
    }

    assert!(
        collector.wait_for_messages(3, Duration::from_secs(5)).await,
        "subscriber received {} of 3 transformed messages",
        collector.count()
    );
    assert!(
        collector
            .get_messages()
            .iter()
            .all(|message| message.payload == b"transformed"),
        "a subscriber received a message that was not transformed"
    );
    assert!(
        publisher.is_connected().await,
        "the broker disconnected the publisher"
    );
}

#[tokio::test]
async fn a_qos1_publish_transformed_without_a_packet_id_is_acknowledged() {
    publish_through_transform(QoS::AtLeastOnce, None).await;
}

#[tokio::test]
async fn a_qos2_publish_transformed_without_a_packet_id_completes() {
    publish_through_transform(QoS::ExactlyOnce, None).await;
}

#[tokio::test]
async fn a_qos0_publish_transformed_to_qos1_is_delivered_and_keeps_the_connection() {
    publish_through_transform(QoS::AtMostOnce, Some(QoS::AtLeastOnce)).await;
}

#[tokio::test]
async fn a_qos1_publish_transformed_to_qos0_is_acknowledged() {
    publish_through_transform(QoS::AtLeastOnce, Some(QoS::AtMostOnce)).await;
}
