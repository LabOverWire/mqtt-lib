#![cfg(feature = "broker")]

use mqtt5::broker::auth::{
    AuthProvider, AuthRateLimiter, AuthResult, EnhancedAuthResult, EnhancedAuthStatus, Identity,
    RateLimitedAuthProvider,
};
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
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use ulid::Ulid;

const METHOD: &str = "DROPPED";

fn address() -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)), 40000)
}

struct HangingProvider;

impl AuthProvider for HangingProvider {
    fn authenticate<'a>(
        &'a self,
        connect: &'a ConnectPacket,
        _client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResult>> + Send + 'a>> {
        Box::pin(async move {
            match connect.username.as_deref() {
                Some("hang") => {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(AuthResult::success())
                }
                Some("slow-failure") => {
                    tokio::time::sleep(Duration::from_millis(1000)).await;
                    Ok(AuthResult::fail(ReasonCode::BadUsernameOrPassword))
                }
                _ => Ok(AuthResult::success()),
            }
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
        auth_data: Option<&'a [u8]>,
        _client_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        Box::pin(async move {
            match auth_data {
                Some(b"bad") => Ok(EnhancedAuthResult::fail(
                    auth_method,
                    ReasonCode::NotAuthorized,
                )),
                Some(b"ok") => Ok(EnhancedAuthResult::success(auth_method)),
                _ => {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok(EnhancedAuthResult::success(auth_method))
                }
            }
        })
    }

    fn reauthenticate<'a>(
        &'a self,
        auth_method: &'a str,
        auth_data: Option<&'a [u8]>,
        client_id: &'a str,
        _user_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = Result<EnhancedAuthResult>> + Send + 'a>> {
        self.authenticate_enhanced(auth_method, auth_data, client_id)
    }
}

fn limited(limiter: AuthRateLimiter) -> RateLimitedAuthProvider {
    RateLimitedAuthProvider::new(Arc::new(HangingProvider), Arc::new(limiter))
}

async fn step(provider: &RateLimitedAuthProvider, data: &'static [u8]) -> EnhancedAuthResult {
    provider
        .authenticate_enhanced_from(METHOD, Some(data), "dropped", address())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_dropped_enhanced_step_does_not_count_against_the_address() {
    let provider = limited(AuthRateLimiter::new(1, 60, 300));

    let dropped = tokio::time::timeout(Duration::from_millis(50), step(&provider, b"hang")).await;
    assert!(dropped.is_err(), "the hanging step must time out");

    let next = step(&provider, b"ok").await;
    assert_eq!(
        next.status,
        EnhancedAuthStatus::Success,
        "no attempt failed, yet the address is refused with {:?}",
        next.reason_code
    );
}

#[tokio::test]
async fn a_dropped_connect_does_not_count_against_the_address() {
    let provider = limited(AuthRateLimiter::new(1, 60, 300));
    let connect = ConnectPacket::new(
        ConnectOptions::new("hanging")
            .with_credentials("hang", Ulid::new().to_string())
            .protocol_options,
    );

    let dropped = tokio::time::timeout(
        Duration::from_millis(50),
        provider.authenticate(&connect, address()),
    )
    .await;
    assert!(dropped.is_err(), "the hanging CONNECT must time out");

    let connect = ConnectPacket::new(
        ConnectOptions::new("fine")
            .with_credentials("fine", Ulid::new().to_string())
            .protocol_options,
    );
    let next = provider.authenticate(&connect, address()).await.unwrap();
    assert!(
        next.authenticated,
        "no attempt failed, yet the address is refused with {:?}",
        next.reason_code
    );
}

async fn read_next(stream: &mut TcpStream, buffer: &mut bytes::BytesMut) -> Option<Packet> {
    tokio::time::timeout(
        Duration::from_secs(15),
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

fn enhanced_connect(client_id: &str, data: &[u8]) -> ConnectPacket {
    let mut connect = ConnectPacket::new(
        ConnectOptions::new(client_id)
            .with_authentication_method(METHOD)
            .protocol_options,
    );
    connect
        .properties
        .set_authentication_data(data.to_vec().into());
    connect
}

async fn start_broker() -> (SocketAddr, tokio::task::JoinHandle<()>) {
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
                lockout_secs: 60,
            },
            ..Default::default()
        });
    let mut broker = MqttBroker::with_config(config)
        .await
        .unwrap()
        .with_auth_provider(Arc::new(HangingProvider));
    let addr = broker.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    (addr, handle)
}

#[tokio::test]
async fn broker_connect_timeout_during_enhanced_auth_does_not_lock_the_address_out() {
    let (addr, handle) = start_broker().await;

    let mut hanging = TcpStream::connect(addr).await.unwrap();
    let mut buffer = bytes::BytesMut::new();
    send(&mut hanging, &enhanced_connect("hanging", b"hang")).await;
    let closed = read_next(&mut hanging, &mut buffer).await;
    assert!(
        closed.is_none(),
        "the broker closes the hanging handshake at its connect timeout, got {closed:?}"
    );

    let mut fine = TcpStream::connect(addr).await.unwrap();
    let mut buffer = bytes::BytesMut::new();
    send(&mut fine, &enhanced_connect("fine", b"ok")).await;
    match read_next(&mut fine, &mut buffer).await {
        Some(Packet::ConnAck(connack)) => assert_eq!(
            connack.reason_code,
            ReasonCode::Success,
            "no attempt from this address failed, yet it is refused"
        ),
        other => panic!("expected CONNACK, got {other:?}"),
    }
    handle.abort();
}

#[tokio::test]
async fn an_attempt_whose_client_disconnects_while_the_provider_runs_still_counts() {
    let (addr, handle) = start_broker().await;

    let mut leaving = TcpStream::connect(addr).await.unwrap();
    send(
        &mut leaving,
        &ConnectPacket::new(
            ConnectOptions::new("leaving")
                .with_credentials("slow-failure", Ulid::new().to_string())
                .protocol_options,
        ),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    leaving.shutdown().await.unwrap();
    drop(leaving);
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let mut next = TcpStream::connect(addr).await.unwrap();
    let mut buffer = bytes::BytesMut::new();
    send(
        &mut next,
        &ConnectPacket::new(
            ConnectOptions::new("next")
                .with_credentials("fine", Ulid::new().to_string())
                .protocol_options,
        ),
    )
    .await;
    match read_next(&mut next, &mut buffer).await {
        Some(Packet::ConnAck(connack)) => assert_eq!(
            connack.reason_code,
            ReasonCode::ConnectionRateExceeded,
            "the provider finished its failed attempt after the client left, so it counts"
        ),
        other => panic!("expected CONNACK, got {other:?}"),
    }
    handle.abort();
}

#[tokio::test]
async fn control_completed_steps_leave_the_address_usable_and_a_failure_counts() {
    let provider = limited(AuthRateLimiter::new(1, 60, 300));
    assert_eq!(
        step(&provider, b"ok").await.status,
        EnhancedAuthStatus::Success
    );
    assert_eq!(
        step(&provider, b"ok").await.status,
        EnhancedAuthStatus::Success
    );
    assert_eq!(
        step(&provider, b"bad").await.status,
        EnhancedAuthStatus::Failed
    );
    let locked = step(&provider, b"ok").await;
    assert_eq!(locked.reason_code, ReasonCode::ConnectionRateExceeded);
}

async fn connected_with_enhanced_auth(addr: SocketAddr, client_id: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut buffer = bytes::BytesMut::new();
    send(&mut stream, &enhanced_connect(client_id, b"ok")).await;
    match read_next(&mut stream, &mut buffer).await {
        Some(Packet::ConnAck(connack)) => assert_eq!(
            connack.reason_code,
            ReasonCode::Success,
            "{client_id} enhanced CONNECT"
        ),
        other => panic!("{client_id}: expected CONNACK, got {other:?}"),
    }
    stream
}

#[tokio::test]
async fn a_reauthentication_the_provider_never_answers_does_not_hold_the_address() {
    let (addr, handle) = start_broker().await;
    let mut hanging = connected_with_enhanced_auth(addr, "reauth-hanging").await;
    let mut waiting = connected_with_enhanced_auth(addr, "reauth-waiting").await;

    send(
        &mut hanging,
        &AuthPacket::re_authenticate(METHOD.to_string(), Some(b"hang".to_vec())).unwrap(),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    send(
        &mut waiting,
        &AuthPacket::re_authenticate(METHOD.to_string(), Some(b"ok".to_vec())).unwrap(),
    )
    .await;

    let mut buffer = bytes::BytesMut::new();
    match read_next(&mut waiting, &mut buffer).await {
        Some(Packet::Auth(auth)) => assert_eq!(
            auth.reason_code,
            ReasonCode::Success,
            "the waiting client's re-authentication"
        ),
        other => panic!(
            "a re-authentication the provider never answered kept the address's only attempt; the next one from that address got {other:?}"
        ),
    }
    let mut buffer = bytes::BytesMut::new();
    assert!(
        read_next(&mut hanging, &mut buffer).await.is_none(),
        "the broker kept the connection whose re-authentication never finished"
    );
    handle.abort();
}
