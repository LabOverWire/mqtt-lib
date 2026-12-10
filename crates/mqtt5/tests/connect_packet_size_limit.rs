#![cfg(feature = "broker")]

use mqtt5::broker::auth::{AuthProvider, AuthResult, EnhancedAuthResult, Identity};
use mqtt5::broker::config::{BrokerConfig, StorageBackend, StorageConfig};
use mqtt5::broker::{BrokerShutdownHandle, MqttBroker};
use mqtt5::error::{MqttError, Result};
use mqtt5::packet::connect::ConnectPacket;
use mqtt5::packet::Packet;
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::transport::packet_io::read_packet_from_stream;
use mqtt5::{MqttClient, QoS};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

const DEFAULT_LIMIT: usize = 65_536;
const ONE_MIB: usize = 1 << 20;
const WAIT: Duration = Duration::from_secs(3);
const METHOD: &str = "TEST-CONTINUE";

struct AlwaysContinue;

impl AuthProvider for AlwaysContinue {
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
        let method = auth_method.to_string();
        Box::pin(async move { Ok(EnhancedAuthResult::continue_auth(method, None)) })
    }
}

struct Broker {
    tcp: SocketAddr,
    #[cfg(feature = "transport-websocket")]
    ws: Option<SocketAddr>,
    #[cfg(feature = "transport-quic")]
    quic: Option<SocketAddr>,
    shutdown: BrokerShutdownHandle,
    run: JoinHandle<Result<()>>,
}

impl Broker {
    async fn start(config: BrokerConfig) -> Self {
        Self::start_with(config, false).await
    }

    async fn start_with(config: BrokerConfig, continue_auth: bool) -> Self {
        let config = config
            .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address"))
            .with_storage(StorageConfig {
                backend: StorageBackend::Memory,
                enable_persistence: false,
                ..Default::default()
            });
        let broker = MqttBroker::with_config(config)
            .await
            .expect("broker starts");
        let mut broker = if continue_auth {
            broker.with_auth_provider(Arc::new(AlwaysContinue))
        } else {
            broker
        };
        let tcp = broker.local_addr().expect("TCP listener bound");
        #[cfg(feature = "transport-websocket")]
        let ws = broker.ws_local_addr();
        #[cfg(feature = "transport-quic")]
        let quic = broker.quic_local_addr();
        let shutdown = broker.shutdown_handle();
        let run = tokio::spawn(async move { broker.run().await });
        Self {
            tcp,
            #[cfg(feature = "transport-websocket")]
            ws,
            #[cfg(feature = "transport-quic")]
            quic,
            shutdown,
            run,
        }
    }

    async fn stop(self) {
        self.shutdown.shutdown();
        tokio::time::timeout(Duration::from_secs(10), self.run)
            .await
            .expect("broker stops")
            .expect("broker task joins")
            .expect("broker run succeeds");
    }
}

fn variable_byte_integer(mut value: usize) -> Vec<u8> {
    let mut encoded = Vec::new();
    loop {
        let byte = u8::try_from(value % 128).expect("7-bit digit");
        value /= 128;
        if value == 0 {
            encoded.push(byte);
            return encoded;
        }
        encoded.push(byte | 0x80);
    }
}

fn length_for_frame(frame_len: usize, overhead: usize) -> usize {
    (1..=4)
        .map(|digits| frame_len - overhead - digits)
        .find(|length| variable_byte_integer(*length).len() == frame_len - overhead - length)
        .expect("a frame length that a Remaining Length can describe")
}

fn method_property(method: &str) -> Vec<u8> {
    let mut property = vec![0x15];
    property.extend_from_slice(&u16::try_from(method.len()).expect("short").to_be_bytes());
    property.extend_from_slice(method.as_bytes());
    property
}

fn padded_properties(leading: &[u8], properties_len: usize) -> Vec<u8> {
    let padding = properties_len - leading.len();
    let last_value = padding % 5;
    let mut properties = leading.to_vec();
    properties.extend(std::iter::repeat_n([0x26, 0, 0, 0, 0], padding / 5 - 1).flatten());
    properties.extend_from_slice(&[0x26, 0, 0, 0, u8::try_from(last_value).expect("< 5")]);
    properties.extend(std::iter::repeat_n(b'p', last_value));
    properties
}

fn connect_frame(client_id: &str, method: Option<&str>, frame_len: usize) -> Vec<u8> {
    let leading = method.map(method_property).unwrap_or_default();
    let fixed_body = 10 + 2 + client_id.len();
    let remaining = length_for_frame(frame_len, 1);
    let properties_len = length_for_frame(remaining, fixed_body);
    let mut frame = vec![0x10];
    frame.extend(variable_byte_integer(remaining));
    frame.extend_from_slice(&[0x00, 0x04, b'M', b'Q', b'T', b'T', 0x05, 0x02, 0x00, 0x3C]);
    frame.extend(variable_byte_integer(properties_len));
    frame.extend(padded_properties(&leading, properties_len));
    frame.extend_from_slice(&u16::try_from(client_id.len()).expect("short").to_be_bytes());
    frame.extend_from_slice(client_id.as_bytes());
    assert_eq!(frame.len(), frame_len);
    frame
}

fn small_connect(client_id: &str, method: Option<&str>) -> Vec<u8> {
    let leading = method.map(method_property).unwrap_or_default();
    let mut body = vec![0x00, 0x04, b'M', b'Q', b'T', b'T', 0x05, 0x02, 0x00, 0x3C];
    body.extend(variable_byte_integer(leading.len()));
    body.extend_from_slice(&leading);
    body.extend_from_slice(&u16::try_from(client_id.len()).expect("short").to_be_bytes());
    body.extend_from_slice(client_id.as_bytes());
    let mut frame = vec![0x10];
    frame.extend(variable_byte_integer(body.len()));
    frame.extend(body);
    frame
}

fn auth_frame(frame_len: usize) -> Vec<u8> {
    let leading = method_property(METHOD);
    let remaining = length_for_frame(frame_len, 1);
    let properties_len = length_for_frame(remaining, 1);
    let mut frame = vec![0xF0];
    frame.extend(variable_byte_integer(remaining));
    frame.push(0x18);
    frame.extend(variable_byte_integer(properties_len));
    frame.extend(padded_properties(&leading, properties_len));
    assert_eq!(frame.len(), frame_len);
    frame
}

fn client_id(name: &str) -> String {
    format!("{name}-{}", ulid::Ulid::new())
}

#[derive(Debug)]
enum Reply {
    Packet(Box<Packet>),
    Closed,
    Silent,
}

async fn reply(stream: &mut TcpStream) -> Reply {
    let mut buffer = bytes::BytesMut::new();
    match tokio::time::timeout(
        WAIT,
        read_packet_from_stream(stream, 5, &mut buffer, 1 << 21),
    )
    .await
    {
        Ok(Ok(packet)) => Reply::Packet(Box::new(packet)),
        Ok(Err(_)) => Reply::Closed,
        Err(_) => Reply::Silent,
    }
}

fn is_successful_connack(reply: &Reply) -> bool {
    matches!(reply, Reply::Packet(packet) if matches!(packet.as_ref(), Packet::ConnAck(connack) if connack.reason_code == ReasonCode::Success))
}

async fn send_and_reply(addr: SocketAddr, frame: Vec<u8>) -> Reply {
    let stream = TcpStream::connect(addr).await.expect("connect");
    let (mut reader, mut writer) = stream.into_split();
    let write = tokio::spawn(async move { writer.write_all(&frame).await.map(|()| writer) });
    let mut buffer = bytes::BytesMut::new();
    let read = tokio::time::timeout(
        WAIT,
        read_packet_from_stream(&mut reader, 5, &mut buffer, 1 << 21),
    )
    .await;
    let written = write.await.expect("writer task");
    match read {
        Ok(Ok(packet)) => Reply::Packet(Box::new(packet)),
        Ok(Err(_)) => Reply::Closed,
        Err(_) if written.is_err() => Reply::Closed,
        Err(_) => Reply::Silent,
    }
}

#[tokio::test]
async fn connect_over_the_default_limit_is_refused_before_its_body_arrives() {
    let broker = Broker::start(BrokerConfig::default()).await;
    let mut stream = TcpStream::connect(broker.tcp).await.expect("connect");
    let mut header = vec![0x10];
    header.extend(variable_byte_integer(ONE_MIB));
    stream.write_all(&header).await.expect("send fixed header");

    let outcome = reply(&mut stream).await;
    assert!(
        matches!(outcome, Reply::Closed),
        "a CONNECT announcing {ONE_MIB} bytes must be refused from its fixed header, got {outcome:?}"
    );
    broker.stop().await;
}

#[tokio::test]
async fn connect_of_empty_user_properties_over_the_limit_is_refused() {
    let broker = Broker::start(BrokerConfig::default()).await;
    let frame = connect_frame(&client_id("big-connect"), None, ONE_MIB);

    let outcome = send_and_reply(broker.tcp, frame).await;
    assert!(
        matches!(outcome, Reply::Closed),
        "a 1 MiB CONNECT must be refused without a CONNACK, got {outcome:?}"
    );
    broker.stop().await;
}

#[tokio::test]
async fn connect_at_the_limit_succeeds_and_one_byte_more_is_refused() {
    let broker = Broker::start(BrokerConfig::default()).await;

    let client = MqttClient::new(client_id("normal"));
    client
        .connect(&format!("mqtt://{}", broker.tcp))
        .await
        .expect("normal CONNECT succeeds");
    client.disconnect().await.expect("disconnect");

    let at_limit = send_and_reply(
        broker.tcp,
        connect_frame(&client_id("at-limit"), None, DEFAULT_LIMIT),
    )
    .await;
    assert!(
        is_successful_connack(&at_limit),
        "a CONNECT of exactly {DEFAULT_LIMIT} bytes must be accepted, got {at_limit:?}"
    );

    let over_limit = send_and_reply(
        broker.tcp,
        connect_frame(&client_id("over-limit"), None, DEFAULT_LIMIT + 1),
    )
    .await;
    assert!(
        matches!(over_limit, Reply::Closed),
        "a CONNECT of {} bytes must be refused, got {over_limit:?}",
        DEFAULT_LIMIT + 1
    );
    broker.stop().await;
}

#[tokio::test]
async fn publish_over_the_connect_limit_is_accepted_after_connack() {
    let broker = Broker::start(BrokerConfig::default()).await;
    let url = format!("mqtt://{}", broker.tcp);

    let subscriber = MqttClient::new(client_id("big-sub"));
    subscriber.connect(&url).await.expect("subscriber connects");
    let (received_tx, mut received_rx) = mpsc::unbounded_channel();
    subscriber
        .subscribe("limit/big", move |message| {
            received_tx.send(message.payload.len()).ok();
        })
        .await
        .expect("subscribe");

    let publisher = MqttClient::new(client_id("big-pub"));
    publisher.connect(&url).await.expect("publisher connects");
    let payload = vec![7u8; 4 * DEFAULT_LIMIT];
    publisher
        .publish_qos("limit/big", payload.clone(), QoS::AtLeastOnce)
        .await
        .expect("publish over the CONNECT limit is acknowledged");

    let received = tokio::time::timeout(WAIT, received_rx.recv())
        .await
        .expect("subscriber receives the message in time");
    assert_eq!(received, Some(payload.len()));

    publisher.disconnect().await.expect("disconnect publisher");
    subscriber
        .disconnect()
        .await
        .expect("disconnect subscriber");
    broker.stop().await;
}

fn is_continue_auth(reply: &Reply) -> bool {
    matches!(reply, Reply::Packet(packet) if matches!(packet.as_ref(), Packet::Auth(auth) if auth.reason_code == ReasonCode::ContinueAuthentication))
}

#[tokio::test]
async fn auth_over_the_limit_before_connack_is_refused() {
    let broker = Broker::start_with(BrokerConfig::default(), true).await;
    let mut stream = TcpStream::connect(broker.tcp).await.expect("connect");
    stream
        .write_all(&small_connect(&client_id("auth"), Some(METHOD)))
        .await
        .expect("send CONNECT");
    let challenge = reply(&mut stream).await;
    assert!(
        is_continue_auth(&challenge),
        "the provider continues the exchange, got {challenge:?}"
    );

    stream
        .write_all(&auth_frame(DEFAULT_LIMIT))
        .await
        .expect("send AUTH at the limit");
    let in_limit = reply(&mut stream).await;
    assert!(
        is_continue_auth(&in_limit),
        "an AUTH of exactly {DEFAULT_LIMIT} bytes is read, got {in_limit:?}"
    );

    let (mut reader, mut writer) = stream.into_split();
    let frame = auth_frame(ONE_MIB);
    let write = tokio::spawn(async move { writer.write_all(&frame).await.map(|()| writer) });
    let mut buffer = bytes::BytesMut::new();
    let read = tokio::time::timeout(
        WAIT,
        read_packet_from_stream(&mut reader, 5, &mut buffer, 1 << 21),
    )
    .await;
    let written = write.await.expect("writer task");
    assert!(
        matches!(read, Ok(Err(_))) || (read.is_err() && written.is_err()),
        "a 1 MiB AUTH before CONNACK must close the connection, got {read:?}"
    );
    broker.stop().await;
}

#[tokio::test]
async fn raised_limit_accepts_a_larger_connect() {
    let broker =
        Broker::start(BrokerConfig::default().with_max_connect_packet_size(2 * ONE_MIB)).await;
    let outcome = send_and_reply(
        broker.tcp,
        connect_frame(&client_id("raised"), None, ONE_MIB),
    )
    .await;
    assert!(
        is_successful_connack(&outcome),
        "a 1 MiB CONNECT is accepted under a 2 MiB limit, got {outcome:?}"
    );
    broker.stop().await;
}

#[tokio::test]
async fn max_packet_size_caps_the_connect_limit() {
    let config = BrokerConfig::default()
        .with_max_packet_size(4096)
        .with_max_connect_packet_size(ONE_MIB);
    assert_eq!(config.connect_packet_limit(), 4096);
    let broker = Broker::start(config).await;
    let outcome = send_and_reply(broker.tcp, connect_frame(&client_id("capped"), None, 4097)).await;
    assert!(
        matches!(outcome, Reply::Closed),
        "max_packet_size still bounds the CONNECT, got {outcome:?}"
    );
    broker.stop().await;
}

#[tokio::test]
async fn zero_limit_is_refused_by_validation() {
    let config = BrokerConfig::default().with_max_connect_packet_size(0);
    assert!(matches!(
        config.validate(),
        Err(MqttError::Configuration(_))
    ));
    assert!(MqttBroker::with_config(config).await.is_err());
}

#[test]
fn config_without_the_field_uses_the_default() {
    let empty: BrokerConfig = serde_json::from_str("{}").expect("empty config parses");
    assert_eq!(empty.max_connect_packet_size, DEFAULT_LIMIT);

    let partial: BrokerConfig =
        serde_json::from_str(r#"{"max_packet_size": 2048}"#).expect("partial config parses");
    assert_eq!(partial.max_connect_packet_size, DEFAULT_LIMIT);
    assert_eq!(partial.connect_packet_limit(), 2048);

    let explicit: BrokerConfig = serde_json::from_str(r#"{"max_connect_packet_size": 1000}"#)
        .expect("explicit config parses");
    assert_eq!(explicit.max_connect_packet_size, 1000);
    assert_eq!(
        BrokerConfig::default().max_connect_packet_size,
        DEFAULT_LIMIT
    );
}

#[cfg(feature = "transport-websocket")]
#[tokio::test]
async fn connect_over_the_limit_is_refused_over_websocket() {
    use mqtt5::broker::config::WebSocketConfig as BrokerWebSocketConfig;
    use mqtt5::transport::websocket::{WebSocketConfig, WebSocketTransport};
    use mqtt5::Transport;

    let broker = Broker::start(
        BrokerConfig::default().with_websocket(
            BrokerWebSocketConfig::new()
                .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address")),
        ),
    )
    .await;
    let ws = broker.ws.expect("WebSocket listener bound");

    let mut accepted = WebSocketTransport::new(
        WebSocketConfig::new(&format!("ws://{ws}/mqtt")).expect("ws config"),
    );
    accepted.connect().await.expect("WebSocket handshake");
    accepted
        .write(&connect_frame(&client_id("ws-ok"), None, DEFAULT_LIMIT))
        .await
        .expect("send CONNECT at the limit");
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(WAIT, accepted.read(&mut buf))
        .await
        .expect("CONNACK in time")
        .expect("CONNACK read");
    assert!(
        n >= 4 && buf[0] == 0x20 && buf[3] == 0x00,
        "a CONNECT at the limit is accepted over WebSocket, got {:02x?}",
        &buf[..n]
    );

    let mut refused = WebSocketTransport::new(
        WebSocketConfig::new(&format!("ws://{ws}/mqtt")).expect("ws config"),
    );
    refused.connect().await.expect("WebSocket handshake");
    refused
        .write(&connect_frame(&client_id("ws-big"), None, ONE_MIB))
        .await
        .expect("send 1 MiB CONNECT");
    let outcome = tokio::time::timeout(WAIT, refused.read(&mut buf))
        .await
        .expect("the broker answers or closes in time");
    assert!(
        !matches!(outcome, Ok(n) if n > 0),
        "a 1 MiB CONNECT must be refused over WebSocket without a CONNACK, got {outcome:?} {:02x?}",
        &buf[..outcome.as_ref().map_or(0, |n| *n)]
    );
    broker.stop().await;
}

#[cfg(feature = "transport-quic")]
mod quic {
    use super::*;
    use mqtt5::broker::config::QuicConfig as BrokerQuicConfig;
    use mqtt5::transport::{QuicConfig, QuicSplitResult, QuicTransport};
    use mqtt5::Transport;
    use std::path::PathBuf;
    use std::sync::Once;

    const CERT: &str = "../../test_certs/server.pem";
    const KEY: &str = "../../test_certs/server.key";
    const MALFORMED_PINGREQ: [u8; 2] = [0xC1, 0x00];

    static CRYPTO_PROVIDER: Once = Once::new();

    async fn quic_broker(continue_auth: bool) -> Broker {
        CRYPTO_PROVIDER.call_once(|| {
            rustls::crypto::ring::default_provider()
                .install_default()
                .expect("install crypto provider");
        });
        Broker::start_with(
            BrokerConfig::default().with_quic(
                BrokerQuicConfig::new(PathBuf::from(CERT), PathBuf::from(KEY))
                    .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind address")),
            ),
            continue_auth,
        )
        .await
    }

    async fn open(addr: SocketAddr) -> QuicSplitResult {
        let mut transport =
            QuicTransport::new(QuicConfig::new(addr, "localhost").with_verify_server_cert(false));
        transport.connect().await.expect("QUIC handshake");
        transport.into_split().expect("split transport")
    }

    async fn first_bytes(split: &mut QuicSplitResult) -> Option<Vec<u8>> {
        let mut header = [0u8; 2];
        match tokio::time::timeout(WAIT, split.recv.read_exact(&mut header)).await {
            Ok(Ok(())) => Some(header.to_vec()),
            _ => None,
        }
    }

    #[tokio::test]
    async fn connect_over_the_limit_is_refused_over_quic() {
        let broker = quic_broker(false).await;
        let addr = broker.quic.expect("QUIC endpoint bound");

        let mut accepted = open(addr).await;
        accepted
            .send
            .write_all(&connect_frame(&client_id("quic-ok"), None, DEFAULT_LIMIT))
            .await
            .expect("send CONNECT at the limit");
        let header = first_bytes(&mut accepted).await;
        assert_eq!(
            header.as_deref().map(|bytes| bytes[0]),
            Some(0x20),
            "a CONNECT at the limit is answered with a CONNACK over QUIC"
        );

        let mut refused = open(addr).await;
        let frame = connect_frame(&client_id("quic-big"), None, ONE_MIB);
        let written = refused.send.write_all(&frame).await;
        let header = first_bytes(&mut refused).await;
        assert!(
            header.is_none(),
            "a 1 MiB CONNECT must be refused over QUIC without a CONNACK, got {header:02x?} after write {written:?}"
        );
        broker.stop().await;
    }

    #[tokio::test]
    async fn data_streams_are_not_read_before_connack() {
        let broker = quic_broker(true).await;
        let addr = broker.quic.expect("QUIC endpoint bound");
        let mut split = open(addr).await;
        split
            .send
            .write_all(&small_connect(&client_id("quic-auth"), Some(METHOD)))
            .await
            .expect("send CONNECT");
        let challenge = first_bytes(&mut split).await;
        assert_eq!(
            challenge.as_deref().map(|bytes| bytes[0]),
            Some(0xF0),
            "the provider continues the exchange with AUTH"
        );
        let rest = usize::from(challenge.as_deref().map_or(0, |bytes| bytes[1]));
        let mut body = vec![0u8; rest];
        split.recv.read_exact(&mut body).await.expect("AUTH body");

        let mut data = split.connection.open_uni().await.expect("open data stream");
        data.write_all(&MALFORMED_PINGREQ)
            .await
            .expect("send on the data stream");
        tokio::time::sleep(Duration::from_millis(500)).await;

        assert!(
            split.connection.close_reason().is_none(),
            "a data stream must not be read before CONNACK, but the connection closed: {:?}",
            split.connection.close_reason()
        );
        split
            .send
            .write_all(&auth_frame(64))
            .await
            .expect("send AUTH");
        let next = first_bytes(&mut split).await;
        assert_eq!(
            next.as_deref().map(|bytes| bytes[0]),
            Some(0xF0),
            "the exchange continues on the control stream"
        );
        broker.stop().await;
    }
}
