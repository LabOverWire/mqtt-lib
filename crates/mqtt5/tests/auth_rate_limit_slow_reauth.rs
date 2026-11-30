#![cfg(feature = "broker")]

use mqtt5::broker::auth::{AuthProvider, AuthResult, EnhancedAuthResult, Identity};
use mqtt5::broker::config::{AuthConfig, RateLimitConfig, StorageBackend, StorageConfig};
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::error::Result;
use mqtt5::packet::auth::AuthPacket;
use mqtt5::packet::connect::ConnectPacket;
use mqtt5::packet::{MqttPacket, Packet};
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::transport::packet_io::read_packet_from_stream;
use mqtt5::types::ConnectOptions;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const METHOD: &str = "SLOW";
const CLIENTS: usize = 6;

struct SlowReauthProvider;

impl AuthProvider for SlowReauthProvider {
    fn authenticate<'a>(
        &'a self,
        _connect: &'a ConnectPacket,
        _client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResult>> + Send + 'a>> {
        Box::pin(async { Ok(AuthResult::success()) })
    }

    fn authorize_publish<'a>(
        &'a self,
        _identity: Identity<'a>,
        _topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }

    fn authorize_subscribe<'a>(
        &'a self,
        _identity: Identity<'a>,
        _topic_filter: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { true })
    }

    fn supports_enhanced_auth(&self) -> bool {
        true
    }

    fn authenticate_enhanced<'a>(
        &'a self,
        auth_method: &'a str,
        _auth_data: Option<&'a [u8]>,
        _client_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        Box::pin(async move { Ok(EnhancedAuthResult::success(auth_method)) })
    }

    fn reauthenticate<'a>(
        &'a self,
        auth_method: &'a str,
        _auth_data: Option<&'a [u8]>,
        _client_id: &'a str,
        _user_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(6)).await;
            Ok(EnhancedAuthResult::success(auth_method))
        })
    }
}

async fn read_next(stream: &mut TcpStream, buffer: &mut bytes::BytesMut) -> Option<Packet> {
    tokio::time::timeout(
        Duration::from_secs(20),
        read_packet_from_stream(stream, 5, buffer, 1 << 20),
    )
    .await
    .ok()?
    .ok()
}

async fn send(stream: &mut TcpStream, packet: &impl MqttPacket) {
    let mut bytes = Vec::new();
    packet.encode(&mut bytes).unwrap();
    stream.write_all(&bytes).await.unwrap();
}

async fn connected(addr: SocketAddr, client_id: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut buffer = bytes::BytesMut::new();
    let mut connect = ConnectPacket::new(
        ConnectOptions::new(client_id)
            .with_authentication_method(METHOD)
            .protocol_options,
    );
    connect
        .properties
        .set_authentication_data(b"ok".to_vec().into());
    send(&mut stream, &connect).await;
    match read_next(&mut stream, &mut buffer).await {
        Some(Packet::ConnAck(connack)) => assert_eq!(connack.reason_code, ReasonCode::Success),
        other => panic!("{client_id}: expected CONNACK, got {other:?}"),
    }
    stream
}

#[tokio::test]
async fn simultaneous_slow_but_successful_reauthentications_from_one_address_all_succeed() {
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: false,
            ..Default::default()
        })
        .with_auth(AuthConfig {
            allow_anonymous: true,
            rate_limit: RateLimitConfig {
                enabled: true,
                max_attempts: 5,
                window_secs: 60,
                lockout_secs: 300,
            },
            ..Default::default()
        });
    let mut broker = MqttBroker::with_config(config)
        .await
        .unwrap()
        .with_auth_provider(Arc::new(SlowReauthProvider));
    let addr = broker.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut streams = Vec::new();
    for index in 0..CLIENTS {
        streams.push(connected(addr, &format!("slow-reauth-{index}")).await);
    }
    let started = Instant::now();
    let tasks: Vec<_> = streams
        .into_iter()
        .enumerate()
        .map(|(index, mut stream)| {
            tokio::spawn(async move {
                send(
                    &mut stream,
                    &AuthPacket::re_authenticate(METHOD.to_string(), Some(b"slow".to_vec()))
                        .unwrap(),
                )
                .await;
                let mut buffer = bytes::BytesMut::new();
                let answer = read_next(&mut stream, &mut buffer).await;
                (index, answer, started.elapsed())
            })
        })
        .collect();
    let mut outcomes = Vec::new();
    for task in tasks {
        let (index, answer, elapsed) = task.await.unwrap();
        let verdict = match answer {
            Some(Packet::Auth(auth)) => format!("AUTH {:?}", auth.reason_code),
            Some(other) => format!("{other:?}"),
            None => "connection closed without a packet".to_string(),
        };
        outcomes.push(format!("client {index}: {verdict} after {elapsed:?}"));
    }
    handle.abort();
    let failed = outcomes
        .iter()
        .filter(|line| !line.contains("AUTH Success"))
        .count();
    assert_eq!(failed, 0, "outcomes: {outcomes:#?}");
}
