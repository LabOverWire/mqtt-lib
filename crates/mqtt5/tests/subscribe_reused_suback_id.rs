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
    subscribes: mpsc::UnboundedSender<(u16, String)>,
    mut subacks: mpsc::UnboundedReceiver<u16>,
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
                    if subscribes.send((subscribe.packet_id, subscribe.filters[0].filter.clone())).is_err() {
                        return;
                    }
                    None
                }
                Some(Packet::PingReq) => Some(Packet::PingResp),
                Some(_) => None,
                None => return,
            },
            id = subacks.recv() => id.map(|id| Packet::SubAck(SubAckPacket::new(id).add_reason_code(SubAckReasonCode::GrantedQoS0))),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_an_answered_subscribe_keeps_the_entry_of_a_subscribe_that_reused_its_id() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (subscribes_tx, mut subscribes) = mpsc::unbounded_channel();
    let (subacks, subacks_rx) = mpsc::unbounded_channel();
    tokio::spawn(serve(listener, subscribes_tx, subacks_rx));

    let client = MqttClient::new("reused-suback-id");
    client.connect(&format!("mqtt://{addr}")).await.unwrap();

    let mut first = Box::pin(client.subscribe("reuse/first", |_| {}));
    let (first_id, first_topic) = tokio::select! {
        result = &mut first => panic!("first subscribe ended before its SUBACK: {result:?}"),
        seen = subscribes.recv() => seen.unwrap(),
    };
    assert_eq!(first_topic, "reuse/first");
    subacks.send(first_id).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    for i in 0..(u32::from(u16::MAX) - 1) {
        client
            .publish_qos1("reuse/wrap", i.to_be_bytes().to_vec())
            .await
            .unwrap();
    }

    let second_client = client.clone();
    let second = tokio::spawn(async move { second_client.subscribe("reuse/second", |_| {}).await });
    let (second_id, second_topic) = subscribes.recv().await.unwrap();
    assert_eq!(second_topic, "reuse/second");
    assert_eq!(
        second_id, first_id,
        "precondition: the second subscribe must reuse the first subscribe's packet id"
    );

    drop(first);
    subacks.send(second_id).unwrap();

    let outcome = tokio::time::timeout(Duration::from_secs(5), second)
        .await
        .map(|joined| joined.unwrap());
    tracing::info!(first_id, second_id, outcome = ?outcome, "second subscribe outcome");
    assert!(
        matches!(outcome, Ok(Ok(_))),
        "the second subscribe did not get its SUBACK after the first subscribe was dropped: {outcome:?}"
    );
}
