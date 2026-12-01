#![cfg(feature = "broker")]

use mqtt5::broker::auth::PasswordAuthProvider;
use mqtt5::broker::config::{AuthConfig, RateLimitConfig, StorageBackend, StorageConfig};
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::packet::connect::ConnectPacket;
use mqtt5::packet::{MqttPacket, Packet};
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::transport::packet_io::read_packet_from_stream;
use mqtt5::types::ConnectOptions;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

const USERNAME: &str = "alice";
static SECRET: LazyLock<String> = LazyLock::new(|| ulid::Ulid::new().to_string());

fn wrong_secret() -> String {
    format!("{}-wrong", *SECRET)
}

fn config(password_file: PathBuf, enabled: bool) -> BrokerConfig {
    BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: false,
            ..Default::default()
        })
        .with_auth(AuthConfig {
            allow_anonymous: false,
            password_file: Some(password_file),
            rate_limit: RateLimitConfig {
                enabled,
                max_attempts: 3,
                window_secs: 60,
                lockout_secs: 60,
            },
            ..Default::default()
        })
}

async fn connack(addr: SocketAddr, client_id: &str, password: &str) -> ReasonCode {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut bytes = Vec::new();
    ConnectPacket::new(
        ConnectOptions::new(client_id)
            .with_credentials(USERNAME, password)
            .protocol_options,
    )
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
        Ok(Ok(Packet::ConnAck(c))) => c.reason_code,
        other => panic!("expected CONNACK, got {other:?}"),
    }
}

fn setup(enabled: bool) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let password_file = dir.path().join("passwords");
    let hash = PasswordAuthProvider::hash_password(&SECRET).unwrap();
    std::fs::write(&password_file, format!("{USERNAME}:{hash}\n")).unwrap();
    let path = dir.path().join("broker.json");
    std::fs::write(
        &path,
        serde_json::to_string(&config(password_file.clone(), enabled)).unwrap(),
    )
    .unwrap();
    (dir, path, password_file)
}

#[tokio::test]
async fn a_reload_enabling_the_limit_limits_the_config_built_provider() {
    let (_dir, path, password_file) = setup(false);
    let mut broker =
        MqttBroker::with_config_file(config(password_file.clone(), false), path.clone())
            .await
            .unwrap();
    let reload = broker.manual_reload_sender().unwrap();
    let addr = broker.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    std::fs::write(
        &path,
        serde_json::to_string(&config(password_file, true)).unwrap(),
    )
    .unwrap();
    reload.send(()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    for attempt in 0..3 {
        let code = connack(addr, &format!("bad-{attempt}"), &wrong_secret()).await;
        assert_eq!(code, ReasonCode::BadUsernameOrPassword, "attempt {attempt}");
    }
    assert_eq!(
        connack(addr, "good", &SECRET).await,
        ReasonCode::ConnectionRateExceeded
    );
    handle.abort();
}

#[tokio::test]
async fn a_lockout_survives_an_unchanged_reload_of_a_config_built_provider() {
    let (_dir, path, password_file) = setup(true);
    let mut broker = MqttBroker::with_config_file(config(password_file, true), path)
        .await
        .unwrap();
    let reload = broker.manual_reload_sender().unwrap();
    let addr = broker.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;

    for attempt in 0..3 {
        let code = connack(addr, &format!("bad-{attempt}"), &wrong_secret()).await;
        assert_eq!(code, ReasonCode::BadUsernameOrPassword, "attempt {attempt}");
    }
    assert_eq!(
        connack(addr, "good-before", &SECRET).await,
        ReasonCode::ConnectionRateExceeded
    );
    reload.send(()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        connack(addr, "good-after", &SECRET).await,
        ReasonCode::ConnectionRateExceeded
    );
    handle.abort();
}
