#![cfg(feature = "broker")]

use mqtt5::broker::auth::{AuthProvider, AuthResult, Identity};
use mqtt5::broker::config::{StorageBackend, StorageConfig};
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::error::Result;
use mqtt5::packet::connect::ConnectPacket;
use mqtt5::packet::{MqttPacket, Packet};
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::transport::packet_io::read_packet_from_stream;
use mqtt5::types::ConnectOptions;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

struct DenyAll;

impl AuthProvider for DenyAll {
    fn authenticate<'a>(
        &'a self,
        _connect: &'a ConnectPacket,
        _client_addr: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = Result<AuthResult>> + Send + 'a>> {
        Box::pin(async { Ok(AuthResult::fail(ReasonCode::NotAuthorized)) })
    }

    fn authorize_publish<'a>(
        &'a self,
        _identity: Identity<'a>,
        _topic: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { false })
    }

    fn authorize_subscribe<'a>(
        &'a self,
        _identity: Identity<'a>,
        _topic_filter: &'a str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { false })
    }
}

async fn connack(addr: SocketAddr, client_id: &str) -> ReasonCode {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut bytes = Vec::new();
    ConnectPacket::new(ConnectOptions::new(client_id).protocol_options)
        .encode(&mut bytes)
        .unwrap();
    stream.write_all(&bytes).await.unwrap();
    let mut buffer = bytes::BytesMut::new();
    match tokio::time::timeout(
        Duration::from_secs(5),
        read_packet_from_stream(&mut stream, 5, &mut buffer, 1 << 20),
    )
    .await
    {
        Ok(Ok(Packet::ConnAck(connack))) => connack.reason_code,
        other => panic!("expected CONNACK, got {other:?}"),
    }
}

fn config() -> BrokerConfig {
    BrokerConfig::default()
        .with_sys_topics_enabled(false)
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory))
}

async fn reload_and_connect(install_provider: bool) -> (ReasonCode, ReasonCode) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    std::fs::write(&path, serde_json::to_string(&config()).unwrap()).unwrap();
    let mut broker = MqttBroker::with_config_file(config(), path.clone())
        .await
        .unwrap();
    if install_provider {
        broker = broker.with_auth_provider(Arc::new(DenyAll));
    }
    let addr = broker.local_addr().unwrap();
    let reload = broker.manual_reload_sender().unwrap();
    let handle = tokio::spawn(async move { broker.run().await });
    tokio::time::sleep(Duration::from_millis(100)).await;

    let before = connack(addr, "before").await;
    let mut changed = config();
    changed.max_clients += 1;
    std::fs::write(&path, serde_json::to_string(&changed).unwrap()).unwrap();
    reload.send(()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let after = connack(addr, "after").await;
    handle.abort();
    (before, after)
}

#[tokio::test]
async fn control_without_an_installed_provider_a_reload_keeps_accepting_anonymous_clients() {
    let (before, after) = reload_and_connect(false).await;
    assert_eq!(before, ReasonCode::Success);
    assert_eq!(after, ReasonCode::Success);
}

#[tokio::test]
async fn a_config_reload_keeps_the_installed_provider() {
    let (before, after) = reload_and_connect(true).await;
    assert_eq!(before, ReasonCode::NotAuthorized);
    assert_eq!(after, ReasonCode::NotAuthorized);
}
