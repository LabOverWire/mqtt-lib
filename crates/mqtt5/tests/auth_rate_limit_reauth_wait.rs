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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const METHOD: &str = "PROBE";

struct SlowConnectProvider;

impl AuthProvider for SlowConnectProvider {
    fn authenticate<'a>(
        &'a self,
        connect: &'a ConnectPacket,
        _client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResult>> + Send + 'a>> {
        Box::pin(async move {
            if connect.username.as_deref() == Some("hog") {
                tokio::time::sleep(Duration::from_secs(9)).await;
            }
            Ok(AuthResult::success())
        })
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
        Box::pin(async move { Ok(EnhancedAuthResult::success(auth_method)) })
    }
}

async fn send(stream: &mut TcpStream, packet: &impl MqttPacket) {
    let mut bytes = Vec::new();
    packet.encode(&mut bytes).unwrap();
    stream.write_all(&bytes).await.unwrap();
}

async fn hog_loop(addr: SocketAddr, index: usize, stop: Arc<AtomicBool>) {
    let mut round = 0;
    while !stop.load(Ordering::SeqCst) {
        let Ok(mut stream) = TcpStream::connect(addr).await else {
            continue;
        };
        let mut connect = ConnectPacket::new(
            ConnectOptions::new(format!("hog-{index}-{round}")).protocol_options,
        );
        connect.username = Some("hog".to_string());
        send(&mut stream, &connect).await;
        let mut buffer = bytes::BytesMut::new();
        let _ = tokio::time::timeout(
            Duration::from_secs(15),
            read_packet_from_stream(&mut stream, 5, &mut buffer, 1 << 20),
        )
        .await;
        round += 1;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reauthentication_is_answered_within_its_wait_while_connects_keep_the_address_busy() {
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
                max_attempts: 1,
                window_secs: 60,
                lockout_secs: 300,
            },
            ..Default::default()
        });
    let mut broker = MqttBroker::with_config(config)
        .await
        .unwrap()
        .with_auth_provider(Arc::new(SlowConnectProvider));
    let addr = broker.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut buffer = bytes::BytesMut::new();
    let mut connect = ConnectPacket::new(
        ConnectOptions::new("victim")
            .with_authentication_method(METHOD)
            .protocol_options,
    );
    connect
        .properties
        .set_authentication_data(b"ok".to_vec().into());
    send(&mut stream, &connect).await;
    let connack = read_packet_from_stream(&mut stream, 5, &mut buffer, 1 << 20)
        .await
        .unwrap();
    assert!(matches!(connack, Packet::ConnAck(ref c) if c.reason_code == ReasonCode::Success));

    let stop = Arc::new(AtomicBool::new(false));
    let hogs: Vec<_> = (0..8)
        .map(|index| tokio::spawn(hog_loop(addr, index, Arc::clone(&stop))))
        .collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    send(
        &mut stream,
        &AuthPacket::re_authenticate(METHOD.to_string(), Some(b"again".to_vec())).unwrap(),
    )
    .await;
    let answer = tokio::time::timeout(
        Duration::from_secs(12),
        read_packet_from_stream(&mut stream, 5, &mut buffer, 1 << 20),
    )
    .await;
    stop.store(true, Ordering::SeqCst);
    for hog in hogs {
        hog.await.unwrap();
    }
    handle.abort();
    match answer {
        Ok(Ok(Packet::Auth(auth))) => assert_eq!(auth.reason_code, ReasonCode::Success),
        Ok(Ok(Packet::Disconnect(disconnect))) => {
            assert_eq!(disconnect.reason_code, ReasonCode::ConnectionRateExceeded);
        }
        other => panic!(
            "a re-authentication waiting behind CONNECTs from its address got no answer within 12 s: {other:?}"
        ),
    }
}
