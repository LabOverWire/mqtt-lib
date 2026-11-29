use mqtt5::client::{AuthHandler, AuthResponse};
use mqtt5::error::MqttError;
use mqtt5::packet::auth::AuthPacket;
use mqtt5::packet::MqttPacket;
use mqtt5::types::ConnectOptions;
use mqtt5::MqttClient;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpSocket;
use tokio::sync::oneshot;

const METHOD: &str = "test-method";

struct BigAnswer;

impl AuthHandler for BigAnswer {
    fn handle_challenge<'a>(
        &'a self,
        _auth_method: &'a str,
        _challenge_data: Option<&'a [u8]>,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResponse, MqttError>> + Send + 'a>> {
        Box::pin(async move { Ok(AuthResponse::Continue(vec![0xAB; 60_000])) })
    }
}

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

#[derive(Debug)]
struct Seen {
    packet_types: Vec<u8>,
    truncated_tail: usize,
    last_bytes: Vec<u8>,
}

fn split_packets(bytes: &[u8]) -> Seen {
    let mut packet_types = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        match packet_len(&bytes[offset..]) {
            Some(len) if offset + len <= bytes.len() => {
                packet_types.push(bytes[offset] & 0xF0);
                offset += len;
            }
            _ => break,
        }
    }
    Seen {
        packet_types,
        truncated_tail: bytes.len() - offset,
        last_bytes: bytes[bytes.len().saturating_sub(4)..].to_vec(),
    }
}

async fn run(challenges: usize, stall: bool) -> Seen {
    run_with(challenges, stall, true, Duration::from_secs(20))
        .await
        .0
}

async fn run_with(
    challenges: usize,
    stall: bool,
    drain: bool,
    packet_timeout: Duration,
) -> (Seen, Duration) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(2048).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(4).unwrap();
    let addr = listener.local_addr().unwrap();
    let (drain_tx, drain_rx) = oneshot::channel::<()>();
    let mut drain_tx = Some(drain_tx);
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut received = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(len) = packet_len(&received) {
                if received.len() >= len {
                    received.drain(..len);
                    break;
                }
            }
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0);
            received.extend_from_slice(&chunk[..read]);
        }
        let mut challenge = Vec::new();
        AuthPacket::continue_authentication(METHOD.to_string(), None)
            .unwrap()
            .encode(&mut challenge)
            .unwrap();
        for _ in 0..challenges {
            stream.write_all(&challenge).await.unwrap();
        }
        if stall {
            drain_rx.await.unwrap();
        }
        loop {
            match tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk)).await {
                Ok(Ok(0) | Err(_)) | Err(_) => break,
                Ok(Ok(read)) => received.extend_from_slice(&chunk[..read]),
            }
        }
        split_packets(&received)
    });

    let client = MqttClient::with_options(
        ConnectOptions::new("disconnect-during-auth-write")
            .with_authentication_method(METHOD)
            .with_connect_packet_timeout(packet_timeout),
    );
    client.set_auth_handler(BigAnswer).await;
    let connecting = {
        let client = client.clone();
        let url = format!("mqtt://{addr}");
        tokio::spawn(async move { client.connect(&url).await })
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    let disconnecting = {
        let client = client.clone();
        tokio::spawn(async move { client.disconnect().await })
    };
    let started = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(300)).await;
    if drain {
        if let Some(tx) = drain_tx.take() {
            let _ = tx.send(());
        }
    }
    let disconnected = tokio::time::timeout(Duration::from_secs(60), disconnecting)
        .await
        .unwrap()
        .unwrap();
    let disconnect_took = started.elapsed();
    if let Some(tx) = drain_tx.take() {
        let _ = tx.send(());
    }
    let connected = tokio::time::timeout(Duration::from_secs(10), connecting)
        .await
        .unwrap()
        .unwrap();
    let seen = server.await.unwrap();
    tracing::info!(
        ?disconnected,
        ?disconnect_took,
        ?connected,
        ?seen,
        "observed"
    );
    (seen, disconnect_took)
}

#[tokio::test]
async fn disconnect_during_a_blocked_auth_write_returns_promptly() {
    let (_, took) = run_with(32, true, false, Duration::from_secs(30)).await;
    assert!(took < Duration::from_secs(3), "disconnect took {took:?}");
}

#[tokio::test]
async fn control_disconnect_after_auth_exchange_is_a_clean_disconnect() {
    let seen = run(1, false).await;
    assert_eq!(seen.truncated_tail, 0, "{seen:?}");
    assert_eq!(seen.packet_types.last(), Some(&0xE0), "{seen:?}");
}

#[tokio::test]
async fn disconnect_during_a_blocked_auth_write_writes_nothing_after_the_partial_auth() {
    let seen = run(32, true).await;
    assert!(
        seen.truncated_tail > 0,
        "the AUTH write was not cut: {seen:?}"
    );
    assert_eq!(
        seen.last_bytes, [0xAB; 4],
        "bytes were written after a partly written AUTH: {seen:?}"
    );
}
