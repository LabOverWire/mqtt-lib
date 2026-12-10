use mqtt5::client::auth_handlers::ScramSha256AuthHandler;
use mqtt5::packet::auth::AuthPacket;
use mqtt5::packet::connack::ConnAckPacket;
use mqtt5::packet::MqttPacket;
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::types::ConnectOptions;
use mqtt5::MqttClient;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use ulid::Ulid;

const METHOD: &str = "SCRAM-SHA-256";

fn packet_len(buf: &[u8]) -> Option<usize> {
    let mut remaining = 0usize;
    let mut shift = 0;
    for (index, byte) in buf.iter().enumerate().skip(1).take(4) {
        remaining |= usize::from(byte & 0x7F) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            return Some(index + 1 + remaining);
        }
    }
    None
}

async fn read_packet(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(len) = packet_len(&received) {
            if received.len() >= len {
                received.truncate(len);
                return received;
            }
        }
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0);
        received.extend_from_slice(&chunk[..read]);
    }
}

fn client_nonce(connect: &[u8]) -> String {
    let start = connect.windows(2).position(|w| w == b"r=").unwrap() + 2;
    connect[start..]
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'+' || **b == b'/' || **b == b'=')
        .map(|b| char::from(*b))
        .collect()
}

#[derive(Clone, Copy)]
enum ServerFinal {
    WrongInAuth,
    WrongInConnack,
    Omitted,
}

async fn run(server_final: ServerFinal) -> mqtt5::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let connect = read_packet(&mut stream).await;
        let nonce = client_nonce(&connect);
        let server_first = format!("r={nonce}SERVERNONCE,s=c2FsdHNhbHRzYWx0,i=4096");
        let mut challenge = Vec::new();
        AuthPacket::continue_authentication(METHOD.to_string(), Some(server_first.into_bytes()))
            .unwrap()
            .encode(&mut challenge)
            .unwrap();
        stream.write_all(&challenge).await.unwrap();
        let _client_final = read_packet(&mut stream).await;
        let wrong = format!("v={}", "A".repeat(43) + "=").into_bytes();
        let mut bytes = Vec::new();
        if matches!(server_final, ServerFinal::WrongInAuth) {
            AuthPacket::continue_authentication(METHOD.to_string(), Some(wrong.clone()))
                .unwrap()
                .encode(&mut bytes)
                .unwrap();
            stream.write_all(&bytes).await.unwrap();
            bytes.clear();
        }
        let mut connack = ConnAckPacket::new(false, ReasonCode::Success);
        connack
            .properties
            .set_authentication_method(METHOD.to_string());
        if matches!(server_final, ServerFinal::WrongInConnack) {
            connack.properties.set_authentication_data(wrong.into());
        }
        connack.encode(&mut bytes).unwrap();
        stream.write_all(&bytes).await.unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let client = MqttClient::with_options(
        ConnectOptions::new("scram-probe").with_authentication_method(METHOD),
    );
    client
        .set_auth_handler(ScramSha256AuthHandler::new(
            "alice",
            Ulid::new().to_string(),
        ))
        .await;
    let result = client.connect(&format!("mqtt://{addr}")).await;
    server.abort();
    result
}

#[tokio::test]
async fn control_a_wrong_signature_in_an_auth_packet_is_refused() {
    let result = run(ServerFinal::WrongInAuth).await;
    assert!(result.is_err(), "{result:?}");
}

#[tokio::test]
async fn a_wrong_signature_in_connack_is_refused() {
    let result = run(ServerFinal::WrongInConnack).await;
    assert!(
        result.is_err(),
        "client connected to a server whose SCRAM signature was wrong: {result:?}"
    );
}

#[tokio::test]
async fn a_connack_without_a_server_final_is_refused() {
    let result = run(ServerFinal::Omitted).await;
    assert!(
        result.is_err(),
        "client connected to a server that never proved the password: {result:?}"
    );
}
