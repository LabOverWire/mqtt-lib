use bytes::BytesMut;
use mqtt5::packet::connack::ConnAckPacket;
use mqtt5::packet::puback::PubAckPacket;
use mqtt5::packet::suback::{SubAckPacket, SubAckReasonCode};
use mqtt5::packet::unsuback::{UnsubAckPacket, UnsubAckReasonCode};
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::transport::packet_io::{encode_packet_to_buffer, read_packet_from_stream};
use mqtt5::{MqttClient, Packet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

type Seen = Arc<Mutex<Vec<(&'static str, u16)>>>;

async fn serve(
    listener: TcpListener,
    seen: Seen,
    requests: mpsc::UnboundedSender<(&'static str, u16, String)>,
    mut replies: mpsc::UnboundedReceiver<Packet>,
) {
    let (stream, _) = listener.accept().await.unwrap();
    let (mut reader, mut writer) = stream.into_split();
    let mut buffer = BytesMut::new();
    let (packets_tx, mut packets) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok(packet) = read_packet_from_stream(&mut reader, 5, &mut buffer, 1 << 20).await {
            if packets_tx.send(packet).is_err() {
                return;
            }
        }
    });
    loop {
        let reply = tokio::select! {
            packet = packets.recv() => match packet {
                Some(Packet::Connect(_)) => Some(Packet::ConnAck(ConnAckPacket::new(false, ReasonCode::Success))),
                Some(Packet::Publish(publish)) => publish.packet_id.map(|id| {
                    seen.lock().unwrap().push(("PUBLISH", id));
                    Packet::PubAck(PubAckPacket::new(id))
                }),
                Some(Packet::Subscribe(subscribe)) => {
                    seen.lock().unwrap().push(("SUBSCRIBE", subscribe.packet_id));
                    if requests.send(("SUBSCRIBE", subscribe.packet_id, subscribe.filters[0].filter.clone())).is_err() {
                        return;
                    }
                    None
                }
                Some(Packet::Unsubscribe(unsubscribe)) => {
                    seen.lock().unwrap().push(("UNSUBSCRIBE", unsubscribe.packet_id));
                    if requests.send(("UNSUBSCRIBE", unsubscribe.packet_id, unsubscribe.filters[0].clone())).is_err() {
                        return;
                    }
                    None
                }
                Some(Packet::PingReq) => Some(Packet::PingResp),
                Some(_) => None,
                None => return,
            },
            reply = replies.recv() => reply,
        };
        if let Some(reply) = reply {
            let mut out = BytesMut::new();
            encode_packet_to_buffer(&reply, &mut out).unwrap();
            if writer.write_all(&out).await.is_err() {
                return;
            }
        }
    }
}

struct Harness {
    client: MqttClient,
    seen: Seen,
    requests: mpsc::UnboundedReceiver<(&'static str, u16, String)>,
    replies: mpsc::UnboundedSender<Packet>,
}

async fn harness(client_id: &str) -> Harness {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Seen::default();
    let (requests_tx, requests) = mpsc::unbounded_channel();
    let (replies, replies_rx) = mpsc::unbounded_channel();
    tokio::spawn(serve(listener, Arc::clone(&seen), requests_tx, replies_rx));
    let client = MqttClient::new(client_id);
    client.connect(&format!("mqtt://{addr}")).await.unwrap();
    Harness {
        client,
        seen,
        requests,
        replies,
    }
}

fn suback(id: u16, code: SubAckReasonCode) -> Packet {
    Packet::SubAck(SubAckPacket::new(id).add_reason_code(code))
}

async fn wrap_counter(client: &MqttClient) {
    for i in 0..(u32::from(u16::MAX) - 1) {
        client
            .publish_qos1("probe/wrap", i.to_be_bytes().to_vec())
            .await
            .unwrap();
    }
}

fn reuses(seen: &Seen, held_id: u16) -> Vec<(&'static str, u16)> {
    seen.lock()
        .unwrap()
        .iter()
        .skip(1)
        .filter(|(_, id)| *id == held_id)
        .copied()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_subscribe_id_is_not_reused_before_its_suback() {
    let mut h = harness("probe-cancelled-subscribe").await;

    let cancelled = tokio::time::timeout(
        Duration::from_millis(200),
        h.client.subscribe("probe/first", |_| {}),
    )
    .await;
    assert!(
        cancelled.is_err(),
        "precondition: first subscribe must time out: {cancelled:?}"
    );
    let (kind, held_id, topic) = h.requests.recv().await.unwrap();
    assert_eq!((kind, topic.as_str()), ("SUBSCRIBE", "probe/first"));

    wrap_counter(&h.client).await;

    let second_client = h.client.clone();
    let second = tokio::spawn(async move { second_client.subscribe("probe/second", |_| {}).await });
    let (kind, second_id, topic) = h.requests.recv().await.unwrap();
    assert_eq!((kind, topic.as_str()), ("SUBSCRIBE", "probe/second"));

    let reused = reuses(&h.seen, held_id);

    h.replies
        .send(suback(held_id, SubAckReasonCode::NotAuthorized))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.replies
        .send(suback(second_id, SubAckReasonCode::GrantedQoS0))
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .map(|joined| joined.unwrap());

    assert!(
        reused.is_empty(),
        "packet id {held_id} reused while the server has not answered the SUBSCRIBE that used it: {reused:?}; \
         second SUBSCRIBE got id {second_id}; after the late SUBACK(id {held_id}, NotAuthorized) for probe/first \
         and SUBACK(id {second_id}, GrantedQoS0) for probe/second, subscribe(probe/second) returned {outcome:?}"
    );
    assert!(matches!(outcome, Ok(Ok(_))), "{outcome:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_answered_subscribe_id_is_reused_after_its_suback() {
    let mut h = harness("probe-answered-subscribe").await;

    let first_client = h.client.clone();
    let first = tokio::spawn(async move { first_client.subscribe("probe/first", |_| {}).await });
    let (kind, held_id, topic) = h.requests.recv().await.unwrap();
    assert_eq!((kind, topic.as_str()), ("SUBSCRIBE", "probe/first"));
    h.replies
        .send(suback(held_id, SubAckReasonCode::GrantedQoS0))
        .unwrap();
    let first_outcome = first.await.unwrap();
    assert!(first_outcome.is_ok(), "{first_outcome:?}");

    wrap_counter(&h.client).await;

    let second_client = h.client.clone();
    let second = tokio::spawn(async move { second_client.subscribe("probe/second", |_| {}).await });
    let (kind, second_id, topic) = h.requests.recv().await.unwrap();
    assert_eq!((kind, topic.as_str()), ("SUBSCRIBE", "probe/second"));
    assert_eq!(
        second_id, held_id,
        "harness: the counter must wrap back to the first id"
    );
    h.replies
        .send(suback(second_id, SubAckReasonCode::GrantedQoS0))
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .map(|joined| joined.unwrap());
    assert!(matches!(outcome, Ok(Ok(_))), "{outcome:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_cancelled_unsubscribe_id_is_not_reused_before_its_unsuback() {
    let mut h = harness("probe-cancelled-unsubscribe").await;

    let cancelled = tokio::time::timeout(
        Duration::from_millis(200),
        h.client.unsubscribe("probe/first"),
    )
    .await;
    assert!(
        cancelled.is_err(),
        "precondition: unsubscribe must time out: {cancelled:?}"
    );
    let (kind, held_id, _) = h.requests.recv().await.unwrap();
    assert_eq!(kind, "UNSUBSCRIBE");

    wrap_counter(&h.client).await;

    let second_client = h.client.clone();
    let second = tokio::spawn(async move { second_client.subscribe("probe/second", |_| {}).await });
    let (kind, second_id, _) = h.requests.recv().await.unwrap();
    assert_eq!(kind, "SUBSCRIBE");
    let reused = reuses(&h.seen, held_id);
    h.replies
        .send(Packet::UnsubAck(
            UnsubAckPacket::new(held_id).add_reason_code(UnsubAckReasonCode::Success),
        ))
        .unwrap();
    h.replies
        .send(suback(second_id, SubAckReasonCode::GrantedQoS0))
        .unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .map(|joined| joined.unwrap());
    assert!(
        reused.is_empty(),
        "packet id {held_id} reused while UNSUBSCRIBE unanswered: {reused:?}; second id {second_id}; {outcome:?}"
    );
    assert!(matches!(outcome, Ok(Ok(_))), "{outcome:?}");
}
