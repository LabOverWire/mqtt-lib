use bytes::BytesMut;
use mqtt5::packet::connack::ConnAckPacket;
use mqtt5::packet::puback::PubAckPacket;
use mqtt5::packet::suback::{SubAckPacket, SubAckReasonCode};
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::transport::packet_io::{encode_packet_to_buffer, read_packet_from_stream};
use mqtt5::{MqttClient, Packet};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

async fn serve(
    listener: TcpListener,
    requests: mpsc::UnboundedSender<(u16, String)>,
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
                Some(Packet::Publish(publish)) => publish.packet_id.map(|id| Packet::PubAck(PubAckPacket::new(id))),
                Some(Packet::Subscribe(subscribe)) => {
                    if requests.send((subscribe.packet_id, subscribe.filters[0].filter.clone())).is_err() {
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

async fn server() -> (
    String,
    mpsc::UnboundedReceiver<(u16, String)>,
    mpsc::UnboundedSender<Packet>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (requests_tx, requests) = mpsc::unbounded_channel();
    let (replies, replies_rx) = mpsc::unbounded_channel();
    tokio::spawn(serve(listener, requests_tx, replies_rx));
    (format!("mqtt://{addr}"), requests, replies)
}

fn suback(id: u16) -> Packet {
    Packet::SubAck(SubAckPacket::new(id).add_reason_code(SubAckReasonCode::GrantedQoS0))
}

async fn wrap_counter(client: &MqttClient) {
    for i in 0..(u32::from(u16::MAX) - 1) {
        client
            .publish_qos1("probe/wrap", i.to_be_bytes().to_vec())
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_suback_frees_a_cancelled_subscribes_id() {
    let (url, mut requests, replies) = server().await;
    let client = MqttClient::new("late-suback-frees-id");
    client.connect(&url).await.unwrap();
    let cancelled = tokio::time::timeout(
        Duration::from_millis(200),
        client.subscribe("probe/first", |_| {}),
    )
    .await;
    assert!(cancelled.is_err(), "{cancelled:?}");
    let (held_id, _) = requests.recv().await.unwrap();
    replies.send(suback(held_id)).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    wrap_counter(&client).await;
    let second_client = client.clone();
    let second = tokio::spawn(async move { second_client.subscribe("probe/second", |_| {}).await });
    let (second_id, _) = requests.recv().await.unwrap();
    replies.send(suback(second_id)).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .map(|joined| joined.unwrap());
    assert_eq!(
        second_id, held_id,
        "id {held_id} still reserved after its late SUBACK; second got {second_id}; {outcome:?}"
    );
    assert!(matches!(outcome, Ok(Ok(_))), "{outcome:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_frees_a_cancelled_subscribes_id() {
    let (first_url, mut first_requests, _first_replies) = server().await;
    let (second_url, mut requests, replies) = server().await;
    let client = MqttClient::new("reconnect");
    client.connect(&first_url).await.unwrap();
    let cancelled = tokio::time::timeout(
        Duration::from_millis(200),
        client.subscribe("probe/first", |_| {}),
    )
    .await;
    assert!(cancelled.is_err(), "{cancelled:?}");
    let (held_id, _) = first_requests.recv().await.unwrap();
    client.disconnect().await.unwrap();
    client.connect(&second_url).await.unwrap();
    wrap_counter(&client).await;
    let second_client = client.clone();
    let second = tokio::spawn(async move { second_client.subscribe("probe/second", |_| {}).await });
    let (second_id, _) = requests.recv().await.unwrap();
    replies.send(suback(second_id)).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .map(|joined| joined.unwrap());
    assert_eq!(
        second_id, held_id,
        "id {held_id} still reserved after a reconnect; second got {second_id}; {outcome:?}"
    );
    assert!(matches!(outcome, Ok(Ok(_))), "{outcome:?}");
}
