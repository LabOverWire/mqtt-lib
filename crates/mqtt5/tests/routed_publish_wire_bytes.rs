#![cfg(feature = "broker")]
use bytes::{Buf, Bytes, BytesMut};
use mqtt5::broker::router::{
    DeliveryLanes, LaneReceivers, MessageRouter, SubscriptionRequest, TakeoverNotice,
};
use mqtt5::encoding::decode_variable_int;
use mqtt5::packet::publish::PublishPacket;
use mqtt5::packet::FixedHeader;
use mqtt5::transport::packet_io::encode_packet_to_buffer;
use mqtt5::{Packet, PacketType, ProtocolVersion, QoS};
use tokio::sync::oneshot;

const PUBLISHER: &str = "publisher";
const ECHO_KEY: &str = "x-origin-client-id";

struct Subscriber {
    client_id: &'static str,
    filter: &'static str,
    qos: QoS,
    subscription_id: Option<u32>,
    retain_as_published: bool,
    no_local: bool,
    protocol_version: ProtocolVersion,
}

const SUBSCRIBERS: [Subscriber; 7] = [
    Subscriber {
        client_id: "v5-exactly-once-rap-id",
        filter: "wire/#",
        qos: QoS::ExactlyOnce,
        subscription_id: Some(7),
        retain_as_published: true,
        no_local: false,
        protocol_version: ProtocolVersion::V5,
    },
    Subscriber {
        client_id: "v5-at-least-once",
        filter: "wire/#",
        qos: QoS::AtLeastOnce,
        subscription_id: None,
        retain_as_published: false,
        no_local: false,
        protocol_version: ProtocolVersion::V5,
    },
    Subscriber {
        client_id: "v5-at-most-once-max-id",
        filter: "wire/+",
        qos: QoS::AtMostOnce,
        subscription_id: Some(268_435_455),
        retain_as_published: true,
        no_local: false,
        protocol_version: ProtocolVersion::V5,
    },
    Subscriber {
        client_id: "v5-exact-filter-id",
        filter: "wire/a",
        qos: QoS::ExactlyOnce,
        subscription_id: Some(1),
        retain_as_published: false,
        no_local: false,
        protocol_version: ProtocolVersion::V5,
    },
    Subscriber {
        client_id: "v311-at-least-once",
        filter: "wire/#",
        qos: QoS::AtLeastOnce,
        subscription_id: None,
        retain_as_published: false,
        no_local: false,
        protocol_version: ProtocolVersion::V311,
    },
    Subscriber {
        client_id: "echo-target",
        filter: "wire/#",
        qos: QoS::AtLeastOnce,
        subscription_id: Some(3),
        retain_as_published: true,
        no_local: false,
        protocol_version: ProtocolVersion::V5,
    },
    Subscriber {
        client_id: PUBLISHER,
        filter: "wire/#",
        qos: QoS::ExactlyOnce,
        subscription_id: None,
        retain_as_published: true,
        no_local: true,
        protocol_version: ProtocolVersion::V5,
    },
];

fn bare_publish() -> PublishPacket {
    PublishPacket::new("wire/a", Bytes::from_static(b"bare"), QoS::AtMostOnce)
}

fn full_publish() -> PublishPacket {
    let mut publish = PublishPacket::new("wire/a", Bytes::from_static(b"full"), QoS::AtLeastOnce);
    publish.retain = true;
    publish.packet_id = Some(42);
    publish.properties.set_payload_format_indicator(true);
    publish.properties.set_message_expiry_interval(3600);
    publish
        .properties
        .set_content_type("application/json".to_string());
    publish
        .properties
        .set_response_topic("wire/reply".to_string());
    publish
        .properties
        .set_correlation_data(Bytes::from_static(&[1, 2, 3]));
    publish
        .properties
        .add_user_property("a".to_string(), "1".to_string());
    publish
        .properties
        .add_user_property("b".to_string(), "2".to_string());
    publish
        .properties
        .add_user_property("a".to_string(), "3".to_string());
    publish.properties.inject_sender(Some("publisher-user"));
    publish.properties.inject_client_id(Some(PUBLISHER));
    publish
}

fn deep_publish() -> PublishPacket {
    let mut publish =
        PublishPacket::new("wire/deep/x", Bytes::from_static(b"deep"), QoS::ExactlyOnce);
    publish.retain = true;
    publish.packet_id = Some(43);
    publish
        .properties
        .add_user_property("x-mqtt-client-id".to_string(), "spoofed".to_string());
    publish.properties.inject_client_id(Some(PUBLISHER));
    publish
}

fn echo_publish() -> PublishPacket {
    let mut publish = PublishPacket::new("wire/a", Bytes::from_static(b"echo"), QoS::ExactlyOnce);
    publish.packet_id = Some(44);
    publish
        .properties
        .add_user_property(ECHO_KEY.to_string(), "echo-target".to_string());
    publish.properties.inject_client_id(Some(PUBLISHER));
    publish
}

const PUBLISHES: [fn() -> PublishPacket; 4] =
    [bare_publish, full_publish, deep_publish, echo_publish];

fn effective_qos(publish_qos: QoS, subscription_qos: QoS) -> QoS {
    if (publish_qos as u8) < (subscription_qos as u8) {
        publish_qos
    } else {
        subscription_qos
    }
}

fn delivered_to(publish: &PublishPacket, subscriber: &Subscriber) -> bool {
    let topic_matches = mqtt5::topic_matches_filter(&publish.topic_name, subscriber.filter);
    let no_local = subscriber.no_local && subscriber.client_id == PUBLISHER;
    let echo = publish.properties.get_user_property_value(ECHO_KEY) == Some(subscriber.client_id);
    topic_matches && !no_local && !echo
}

fn prepared(publish: &PublishPacket, subscriber: &Subscriber) -> PublishPacket {
    let mut message = publish.clone();
    message.packet_id = None;
    message.qos = effective_qos(publish.qos, subscriber.qos);
    message.dup = false;
    message.protocol_version = subscriber.protocol_version.as_u8();
    if !subscriber.retain_as_published {
        message.retain = false;
    }
    if let Some(id) = subscriber.subscription_id {
        message.properties.set_subscription_identifier(id);
    }
    message
}

fn wire_bytes(mut publish: PublishPacket, subscriber: &Subscriber) -> Vec<u8> {
    publish.protocol_version = subscriber.protocol_version.as_u8();
    if publish.qos != QoS::AtMostOnce {
        publish.packet_id = Some(1);
    }
    let mut buffer = BytesMut::new();
    encode_packet_to_buffer(&Packet::Publish(publish), &mut buffer).expect("encode");
    buffer.to_vec()
}

fn decoded(bytes: &[u8], subscriber: &Subscriber) -> PublishPacket {
    let mut buffer = Bytes::copy_from_slice(bytes);
    let first = buffer.get_u8();
    assert_eq!(first >> 4, 3, "not a PUBLISH");
    let remaining = decode_variable_int(&mut buffer).expect("remaining length");
    assert_eq!(remaining as usize, buffer.remaining());
    let header = FixedHeader::new(PacketType::Publish, first & 0x0f, remaining);
    PublishPacket::decode_body_with_version(
        &mut buffer,
        &header,
        subscriber.protocol_version.as_u8(),
    )
    .expect("decode")
}

fn assert_same_publish(actual: &PublishPacket, expected: &PublishPacket, context: &str) {
    assert_eq!(actual.topic_name, expected.topic_name, "{context}: topic");
    assert_eq!(actual.qos, expected.qos, "{context}: qos");
    assert_eq!(actual.retain, expected.retain, "{context}: retain");
    assert_eq!(actual.dup, expected.dup, "{context}: dup");
    assert_eq!(actual.packet_id, expected.packet_id, "{context}: packet id");
    assert_eq!(actual.payload, expected.payload, "{context}: payload");
    assert_eq!(
        actual.properties, expected.properties,
        "{context}: properties"
    );
}

fn expected_on_the_wire(build: fn() -> PublishPacket, subscriber: &Subscriber) -> PublishPacket {
    let mut expected = prepared(&build(), subscriber);
    if expected.qos != QoS::AtMostOnce {
        expected.packet_id = Some(1);
    }
    if subscriber.protocol_version == ProtocolVersion::V311 {
        expected.properties = mqtt5::Properties::default();
    }
    expected
}

async fn wire_router() -> (
    MessageRouter,
    Vec<LaneReceivers>,
    Vec<oneshot::Receiver<TakeoverNotice>>,
) {
    let router = MessageRouter::new().with_echo_suppression_key(ECHO_KEY.to_string());
    let mut receivers = Vec::new();
    let mut takeover_receivers = Vec::new();
    for subscriber in &SUBSCRIBERS {
        let (lanes, lane_receivers) = DeliveryLanes::channel(64);
        let (takeover_tx, takeover_rx) = oneshot::channel();
        router
            .register_client(
                subscriber.client_id.to_string(),
                lanes,
                router.queue_handle(subscriber.client_id),
                takeover_tx,
            )
            .await;
        router
            .subscribe(
                SubscriptionRequest::new(subscriber.client_id, subscriber.filter, subscriber.qos)
                    .with_subscription_id(subscriber.subscription_id)
                    .with_retain_as_published(subscriber.retain_as_published)
                    .with_no_local(subscriber.no_local)
                    .with_protocol_version(subscriber.protocol_version),
            )
            .await
            .expect("subscribe");
        receivers.push(lane_receivers);
        takeover_receivers.push(takeover_rx);
    }
    (router, receivers, takeover_receivers)
}

#[tokio::test]
async fn every_subscriber_receives_the_bytes_of_its_own_prepared_copy() {
    let (router, mut receivers, takeover_receivers) = wire_router().await;
    let mut deliveries = 0;
    for build in PUBLISHES {
        let publish = build();
        router.route_message(&publish, Some(PUBLISHER)).await;
        for (subscriber, receiver) in SUBSCRIBERS.iter().zip(receivers.iter_mut()) {
            let context = format!("{} <- {}", subscriber.client_id, publish.topic_name);
            let Ok(routable) = receiver.try_recv() else {
                assert!(
                    !delivered_to(&publish, subscriber),
                    "{context}: expected a delivery"
                );
                continue;
            };
            assert!(
                delivered_to(&publish, subscriber),
                "{context}: unexpected delivery"
            );
            assert!(
                receiver.try_recv().is_err(),
                "{context}: duplicate delivery"
            );
            let routed_bytes = wire_bytes(routable.restamped().publish, subscriber);
            let old_path_bytes = wire_bytes(prepared(&publish, subscriber), subscriber);
            assert_eq!(routed_bytes, old_path_bytes, "{context}: wire bytes");
            assert_same_publish(
                &decoded(&routed_bytes, subscriber),
                &expected_on_the_wire(build, subscriber),
                &context,
            );
            deliveries += 1;
        }
        let untouched = build();
        assert_same_publish(&publish, &untouched, "publisher copy after routing");
    }
    assert_eq!(takeover_receivers.len(), SUBSCRIBERS.len());
    assert_eq!(deliveries, 21);
}
