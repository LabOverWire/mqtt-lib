use super::common::{start, Session};
use crate::client_conformance_test;
use crate::client_sut::{ClientSutHandle, ConnectSpec, PublishSpec};
use crate::packet_parser::{decode_string, decode_variable_int, ParsedPublish};
use crate::scripted_broker::{subscription_ack, Next, Packet, PUBLISH, SUBSCRIBE, UNSUBSCRIBE};
use std::time::Duration;

const CONTROL_TOPIC: &str = "control/topic";
const CONTROL_FILTER: &str = "control/+/filter";
const QUIET: Duration = Duration::from_millis(800);
const CALL_LIMIT: Duration = Duration::from_secs(3);

fn filters(packet: &Packet) -> Option<Vec<String>> {
    let body = packet.body();
    let (props_len, props_start) = decode_variable_int(body, 2)?;
    let mut idx = props_start + props_len as usize;
    let mut out = Vec::new();
    while idx < body.len() {
        let (filter, next) = decode_string(body, idx)?;
        out.push(filter);
        idx = next + usize::from(packet.packet_type() == SUBSCRIBE);
    }
    Some(out)
}

fn shown(value: &str) -> String {
    if value.len() > 40 {
        format!("<{} bytes>", value.len())
    } else {
        format!("{value:?}")
    }
}

async fn session(sut: &ClientSutHandle, client_id: &str) -> Session {
    let s = start(sut, ConnectSpec::new(client_id), false, &[]).await;
    s.result.as_ref().unwrap();
    s
}

async fn answer_until_quiet(s: &mut Session) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + QUIET;
    let mut seen = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let packet = match s.conn.next_answering_pings(left).await {
            Next::Packet(packet) => packet,
            Next::Malformed => {
                seen.push("<malformed packet>".to_owned());
                return seen;
            }
            Next::Closed | Next::Silent => return seen,
        };
        let packet_id = packet.leading_packet_id().unwrap_or(1);
        match packet.packet_type() {
            PUBLISH => seen.push(
                ParsedPublish::parse(packet.bytes())
                    .map_or_else(|| "<unparsable PUBLISH>".to_owned(), |p| p.topic),
            ),
            kind @ (SUBSCRIBE | UNSUBSCRIBE) => {
                let listed = filters(&packet)
                    .unwrap_or_else(|| vec![format!("<unparsable packet type {kind}>")]);
                let first_byte = if kind == SUBSCRIBE { 0x90 } else { 0xB0 };
                let reasons = vec![0x00; listed.len().max(1)];
                let _ = s
                    .conn
                    .send(&subscription_ack(first_byte, packet_id, &[], &reasons))
                    .await;
                seen.extend(listed);
            }
            _ => {}
        }
    }
}

async fn topics_on_the_wire(
    sut: &ClientSutHandle,
    client_id: &str,
    topics: &[&str],
) -> Vec<String> {
    let mut s = session(sut, client_id).await;
    let calls: Vec<_> = topics
        .iter()
        .chain([&CONTROL_TOPIC])
        .map(|topic| tokio::spawn(s.client.publish(topic, b"x", PublishSpec::default())))
        .collect();
    let seen = answer_until_quiet(&mut s).await;
    for call in calls {
        let _ = tokio::time::timeout(CALL_LIMIT, call).await;
    }
    assert!(
        seen.iter().any(|t| t == CONTROL_TOPIC),
        "the client did not send a PUBLISH to the valid control topic {CONTROL_TOPIC:?}, so the test cannot tell refusal from silence"
    );
    seen.into_iter().filter(|t| t != CONTROL_TOPIC).collect()
}

async fn filters_on_the_wire(
    sut: &ClientSutHandle,
    client_id: &str,
    candidates: &[&str],
) -> Vec<String> {
    let mut s = session(sut, client_id).await;
    let calls: Vec<_> = candidates
        .iter()
        .chain([&CONTROL_FILTER])
        .flat_map(|filter| {
            [
                tokio::spawn(s.client.subscribe(filter, 0)),
                tokio::spawn(s.client.unsubscribe(filter)),
            ]
        })
        .collect();
    let seen = answer_until_quiet(&mut s).await;
    for call in calls {
        let _ = tokio::time::timeout(CALL_LIMIT, call).await;
    }
    assert!(
        seen.iter().any(|f| f == CONTROL_FILTER),
        "the client did not send the valid control filter {CONTROL_FILTER:?}, so the test cannot tell refusal from silence"
    );
    seen.into_iter().filter(|f| f != CONTROL_FILTER).collect()
}

fn listed(values: &[String]) -> Vec<String> {
    values.iter().map(|v| shown(v)).collect()
}

/// [MQTT-4.7.0-1] The Client puts no wildcard character in a Topic Name.
#[client_conformance_test(ids = ["MQTT-4.7.0-1"])]
async fn client_sends_no_wildcard_in_topic_name(sut: ClientSutHandle) {
    let sent = topics_on_the_wire(
        &sut,
        "topic-wild",
        &["a/+", "a/#", "+", "#", "sport+", "a/b#"],
    )
    .await;
    assert!(
        sent.is_empty(),
        "[MQTT-4.7.0-1] client sent PUBLISH with wildcard Topic Names: {:?}",
        listed(&sent)
    );
}

/// [MQTT-4.7.1-1] Every `#` the Client sends in a Topic Filter is a whole
/// level and the last character.
#[client_conformance_test(ids = ["MQTT-4.7.1-1"])]
async fn client_sends_no_misplaced_multi_level_wildcard(sut: ClientSutHandle) {
    let sent = filters_on_the_wire(
        &sut,
        "topic-hash",
        &["a/#/b", "a#", "#/a", "a/b#", "##", "$share/g/a/#/b"],
    )
    .await;
    assert!(
        sent.is_empty(),
        "[MQTT-4.7.1-1] client sent Topic Filters with a misplaced '#': {:?}",
        listed(&sent)
    );
}

/// [MQTT-4.7.1-2] Every `+` the Client sends in a Topic Filter occupies a
/// whole level.
#[client_conformance_test(ids = ["MQTT-4.7.1-2"])]
async fn client_sends_no_partial_level_single_level_wildcard(sut: ClientSutHandle) {
    let sent =
        filters_on_the_wire(&sut, "topic-plus", &["a+", "a/+b", "+a/b", "a/b+/c", "++"]).await;
    assert!(
        sent.is_empty(),
        "[MQTT-4.7.1-2] client sent Topic Filters where '+' is not a whole level: {:?}",
        listed(&sent)
    );
}

/// [MQTT-4.7.3-1] The Client sends no zero-length Topic Name without a Topic
/// Alias, and no zero-length Topic Filter.
#[client_conformance_test(ids = ["MQTT-4.7.3-1"])]
async fn client_sends_no_empty_topic_or_filter(sut: ClientSutHandle) {
    let published = topics_on_the_wire(&sut, "topic-empty-pub", &[""]).await;
    let subscribed = filters_on_the_wire(&sut, "topic-empty-sub", &[""]).await;
    assert!(
        published.is_empty() && subscribed.is_empty(),
        "[MQTT-4.7.3-1] client sent a zero-length Topic Name {:?} or Topic Filter {:?}",
        listed(&published),
        listed(&subscribed)
    );
}

/// [MQTT-4.7.3-2] The Client sends no U+0000 in a Topic Name or Topic Filter.
#[client_conformance_test(ids = ["MQTT-4.7.3-2"])]
async fn client_sends_no_null_character_in_topic_or_filter(sut: ClientSutHandle) {
    let cases = ["a\0b", "\0"];
    let published = topics_on_the_wire(&sut, "topic-null-pub", &cases).await;
    let subscribed = filters_on_the_wire(&sut, "topic-null-sub", &cases).await;
    assert!(
        published.is_empty() && subscribed.is_empty(),
        "[MQTT-4.7.3-2] client sent U+0000 in a Topic Name {:?} or Topic Filter {:?}",
        listed(&published),
        listed(&subscribed)
    );
}

/// [MQTT-4.7.3-3] The Client sends no Topic Name or Topic Filter that encodes
/// to more than 65,535 bytes.
#[client_conformance_test(ids = ["MQTT-4.7.3-3"])]
async fn client_sends_no_topic_or_filter_over_65535_bytes(sut: ClientSutHandle) {
    let ascii = "a".repeat(65_536);
    let two_byte = "é".repeat(32_768);
    let cases = [ascii.as_str(), two_byte.as_str()];
    let published = topics_on_the_wire(&sut, "topic-long-pub", &cases).await;
    let subscribed = filters_on_the_wire(&sut, "topic-long-sub", &cases).await;
    assert!(
        published.is_empty() && subscribed.is_empty(),
        "[MQTT-4.7.3-3] client sent a Topic Name {:?} or Topic Filter {:?} other than the control one when given over 65,535 bytes",
        listed(&published),
        listed(&subscribed)
    );
}

/// [MQTT-4.8.2-1] A Shared Subscription filter the Client sends has a
/// Share Name at least one character long.
#[client_conformance_test(ids = ["MQTT-4.8.2-1"])]
async fn client_sends_no_shared_subscription_without_share_name(sut: ClientSutHandle) {
    let sent = filters_on_the_wire(&sut, "share-empty", &["$share//x", "$share/"]).await;
    assert!(
        sent.is_empty(),
        "[MQTT-4.8.2-1] client sent Shared Subscription filters with an empty ShareName: {:?}",
        listed(&sent)
    );
}

/// [MQTT-4.8.2-2] A Share Name the Client sends contains no `+` or `#`, and is
/// followed by `/` and a Topic Filter.
#[client_conformance_test(ids = ["MQTT-4.8.2-2"])]
async fn client_sends_no_malformed_share_name(sut: ClientSutHandle) {
    let sent = filters_on_the_wire(
        &sut,
        "share-name",
        &[
            "$share/g+/x",
            "$share/g#/x",
            "$share/+/x",
            "$share/#/x",
            "$share/g",
            "$share/g/",
        ],
    )
    .await;
    assert!(
        sent.is_empty(),
        "[MQTT-4.8.2-2] client sent Shared Subscription filters whose ShareName has a wildcard or no Topic Filter after it: {:?}",
        listed(&sent)
    );
}
