#![cfg(feature = "broker")]

use mqtt5::broker::auth::{AuthProvider, AuthResult, EnhancedAuthResult, Identity};
use mqtt5::broker::config::StorageConfig;
use mqtt5::broker::{BrokerConfig, BrokerShutdownHandle, MqttBroker};
use mqtt5::{ConnectOptions, MqttClient, QoS};
use mqtt5_protocol::packet::auth::AuthPacket;
use mqtt5_protocol::packet::connect::ConnectPacket;
use mqtt5_protocol::packet::MqttPacket;
use mqtt5_protocol::protocol::v5::reason_codes::ReasonCode;
use std::future::Future;
use std::io::Write;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::Instant;

const DRAIN_BOUND: Duration = Duration::from_secs(2);
const SUBSCRIBE_STALL_TOPIC: [u8; 15] = [
    0x82, 13, 0, 1, 0, 0, 7, b's', b't', b'a', b'l', b'l', b'/', b't', 0,
];
const PINGREQ: [u8; 2] = [0xC0, 0x00];
const SERVER_SHUTTING_DOWN: [u8; 3] = [0xE0, 0x01, 0x8B];

struct RunningBroker {
    addr: SocketAddr,
    shutdown: BrokerShutdownHandle,
    run: JoinHandle<Instant>,
}

impl RunningBroker {
    async fn start(config: BrokerConfig) -> Self {
        let config = config
            .with_bind_address(([127, 0, 0, 1], 0))
            .with_storage(StorageConfig::new().with_persistence(false));
        let broker = MqttBroker::with_config(config).await.expect("broker binds");
        Self::spawn(broker).await
    }

    async fn start_with_auth(provider: Arc<dyn AuthProvider>) -> Self {
        let config = BrokerConfig::default()
            .with_bind_address(([127, 0, 0, 1], 0))
            .with_storage(StorageConfig::new().with_persistence(false));
        let broker = MqttBroker::with_config(config)
            .await
            .expect("broker binds")
            .with_auth_provider(provider);
        Self::spawn(broker).await
    }

    async fn spawn(mut broker: MqttBroker) -> Self {
        let addr = broker.local_addr().expect("TCP listener bound");
        let shutdown = broker.shutdown_handle();
        let mut ready = broker.ready_receiver();
        let run = tokio::spawn(async move {
            broker.run().await.expect("run returns cleanly");
            Instant::now()
        });
        tokio::time::timeout(Duration::from_secs(5), ready.wait_for(|ready| *ready))
            .await
            .expect("broker becomes ready")
            .expect("ready channel open");
        Self {
            addr,
            shutdown,
            run,
        }
    }

    async fn returned_after(self, shutdown_at: Instant) -> Duration {
        let returned_at = tokio::time::timeout(Duration::from_secs(15), self.run)
            .await
            .expect("run() returns")
            .expect("run task completes");
        returned_at.duration_since(shutdown_at)
    }
}

fn encode(packet: &impl MqttPacket) -> Vec<u8> {
    let mut buffer = bytes::BytesMut::new();
    packet.encode(&mut buffer).expect("packet encodes");
    buffer.to_vec()
}

fn connect_packet(client_id: &str) -> Vec<u8> {
    let options = ConnectOptions::new(client_id).with_keep_alive(Duration::ZERO);
    encode(&ConnectPacket::new(options.protocol_options))
}

fn is_success_connack(reply: &[u8]) -> bool {
    reply.first() == Some(&0x20) && reply.get(3) == Some(&0x00)
}

async fn read_reply(stream: &mut TcpStream, wait: Duration) -> (Vec<u8>, bool) {
    let deadline = Instant::now() + wait;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tokio::time::timeout_at(deadline, stream.read(&mut chunk)).await {
            Ok(Ok(0) | Err(_)) => return (reply, true),
            Ok(Ok(n)) => reply.extend_from_slice(&chunk[..n]),
            Err(_) => return (reply, false),
        }
    }
}

async fn closed_within(stream: &mut TcpStream, wait: Duration) -> bool {
    let (_, closed) = read_reply(stream, wait).await;
    closed
}

async fn connected_client(addr: SocketAddr, client_id: &str) -> TcpStream {
    let mut stream = TcpStream::connect(addr).await.expect("connects");
    stream
        .write_all(&connect_packet(client_id))
        .await
        .expect("CONNECT written");
    let mut connack = [0u8; 2];
    stream
        .read_exact(&mut connack)
        .await
        .expect("CONNACK header");
    let mut body = vec![0u8; usize::from(connack[1])];
    stream.read_exact(&mut body).await.expect("CONNACK body");
    assert_eq!(connack[0], 0x20, "CONNACK expected");
    assert_eq!(body.get(1), Some(&0x00), "successful CONNACK expected");
    stream
}

#[tokio::test]
async fn connections_waiting_for_connect_are_closed_at_shutdown() {
    let broker = RunningBroker::start(BrokerConfig::default()).await;
    let mut silent = TcpStream::connect(broker.addr).await.expect("connects");
    let mut late = TcpStream::connect(broker.addr).await.expect("connects");
    tokio::time::sleep(Duration::from_millis(300)).await;

    let shutdown_at = Instant::now();
    broker.shutdown.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let late_write = late.write_all(&connect_packet("late")).await;
    let (reply, late_closed) = read_reply(&mut late, Duration::from_millis(1500)).await;
    let silent_closed = closed_within(&mut silent, Duration::from_millis(500)).await;
    let took = broker.returned_after(shutdown_at).await;

    assert!(
        !is_success_connack(&reply),
        "CONNECT sent after shutdown got a successful CONNACK (write {late_write:?}): {reply:02x?}"
    );
    assert!(
        took < DRAIN_BOUND,
        "run() returned {took:?} after shutdown with connections waiting for CONNECT"
    );
    assert!(
        late_closed,
        "connection that sent CONNECT after shutdown was left open"
    );
    assert!(silent_closed, "silent connection was left open at shutdown");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_accepted_at_shutdown_is_not_served() {
    const ROUNDS: usize = 40;
    let mut served = 0;
    for _ in 0..ROUNDS {
        let broker = RunningBroker::start(BrokerConfig::default()).await;
        let mut stream = std::net::TcpStream::connect(broker.addr).expect("connects");
        let shutdown_at = Instant::now();
        broker.shutdown.shutdown();
        let reply = if stream.write_all(&connect_packet("raced")).is_ok() {
            stream.set_nonblocking(true).expect("non-blocking");
            let mut stream = TcpStream::from_std(stream).expect("registers");
            read_reply(&mut stream, Duration::from_millis(1500)).await.0
        } else {
            Vec::new()
        };
        if is_success_connack(&reply) {
            served += 1;
        }
        broker.returned_after(shutdown_at).await;
    }
    assert_eq!(
        served, 0,
        "{served} of {ROUNDS} connections accepted at shutdown got a successful CONNACK"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscriber_that_stopped_reading_does_not_hold_shutdown() {
    let broker = RunningBroker::start(BrokerConfig::default()).await;
    let mut stalled = connected_client(broker.addr, "stalled").await;
    stalled
        .write_all(&SUBSCRIBE_STALL_TOPIC)
        .await
        .expect("SUBSCRIBE written");
    let mut suback = [0u8; 6];
    stalled.read_exact(&mut suback).await.expect("SUBACK");
    assert_eq!(suback[0], 0x90, "SUBACK expected: {suback:02x?}");

    let publisher = MqttClient::new("stall-publisher");
    publisher
        .connect(&format!("mqtt://{}", broker.addr))
        .await
        .expect("publisher connects");
    let payload = vec![b'p'; 16 * 1024];
    for _ in 0..500 {
        publisher
            .publish_qos("stall/t", payload.clone(), QoS::AtLeastOnce)
            .await
            .expect("publish accepted");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    for _ in 0..5 {
        publisher
            .publish_qos("stall/t", payload.clone(), QoS::AtLeastOnce)
            .await
            .expect("publish accepted");
    }
    publisher.disconnect().await.expect("publisher disconnects");
    stalled
        .write_all(&PINGREQ)
        .await
        .expect("stalled connection open before shutdown");

    let shutdown_at = Instant::now();
    broker.shutdown.shutdown();
    let took = broker.returned_after(shutdown_at).await;

    let probe_until = Instant::now() + Duration::from_secs(5);
    let mut closed = false;
    while Instant::now() < probe_until {
        if stalled.write_all(&PINGREQ).await.is_err() {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    assert!(
        took < DRAIN_BOUND,
        "run() returned {took:?} after shutdown with a subscriber that stopped reading"
    );
    assert!(
        closed,
        "stalled subscriber's connection still open after shutdown"
    );
}

#[tokio::test]
async fn connected_client_gets_server_shutting_down() {
    let broker = RunningBroker::start(BrokerConfig::default()).await;
    let mut client = connected_client(broker.addr, "control").await;

    let shutdown_at = Instant::now();
    broker.shutdown.shutdown();
    let (reply, closed) = read_reply(&mut client, Duration::from_secs(3)).await;
    let took = broker.returned_after(shutdown_at).await;

    assert_eq!(reply, SERVER_SHUTTING_DOWN, "DISCONNECT 0x8B expected");
    assert!(closed, "connection closed after DISCONNECT");
    assert!(took < DRAIN_BOUND, "run() returned {took:?} after shutdown");
}

struct EndlessChallenge;

impl AuthProvider for EndlessChallenge {
    fn authenticate<'a>(
        &'a self,
        _connect: &'a ConnectPacket,
        _addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = mqtt5::Result<AuthResult>> + Send + 'a>> {
        Box::pin(async { Ok(AuthResult::fail(ReasonCode::BadAuthenticationMethod)) })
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
    ) -> Pin<Box<dyn Future<Output = mqtt5::Result<EnhancedAuthResult>> + Send + 'a>> {
        let method = auth_method.to_string();
        Box::pin(async move {
            Ok(EnhancedAuthResult::continue_auth(
                method,
                Some(b"c".to_vec()),
            ))
        })
    }
}

#[tokio::test]
async fn enhanced_auth_in_progress_is_closed_at_shutdown() {
    let broker = RunningBroker::start_with_auth(Arc::new(EndlessChallenge)).await;
    let mut stream = TcpStream::connect(broker.addr).await.expect("connects");
    let secret = ulid::Ulid::new().to_string().into_bytes();
    let options = ConnectOptions::new("challenged")
        .with_authentication_method("M")
        .with_authentication_data(&secret);
    stream
        .write_all(&encode(&ConnectPacket::new(options.protocol_options)))
        .await
        .expect("CONNECT written");
    let (challenge, _) = read_reply(&mut stream, Duration::from_millis(300)).await;
    assert_eq!(challenge.first(), Some(&0xF0), "AUTH challenge expected");

    let shutdown_at = Instant::now();
    broker.shutdown.shutdown();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let answer =
        AuthPacket::continue_authentication("M".to_string(), Some(secret)).expect("AUTH builds");
    let answer_write = stream.write_all(&encode(&answer)).await;
    let (reply, closed) = read_reply(&mut stream, Duration::from_millis(1500)).await;
    let took = broker.returned_after(shutdown_at).await;

    assert!(
        !is_success_connack(&reply),
        "AUTH sent after shutdown completed the connection (write {answer_write:?}): {reply:02x?}"
    );
    assert!(
        closed,
        "connection in enhanced auth was left open at shutdown"
    );
    assert!(
        took < DRAIN_BOUND,
        "run() returned {took:?} after shutdown with enhanced auth in progress"
    );
}
