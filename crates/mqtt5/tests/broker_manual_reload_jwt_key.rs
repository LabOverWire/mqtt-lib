#![cfg(feature = "broker")]

use base64::prelude::*;
use mqtt5::broker::config::{
    AuthConfig, BrokerConfig, JwtAlgorithm, JwtConfig, StorageBackend, StorageConfig,
};
use mqtt5::broker::MqttBroker;
use mqtt5::ConnectOptions;
use mqtt5_protocol::packet::connect::ConnectPacket;
use mqtt5_protocol::packet::MqttPacket;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use ulid::Ulid;

fn secret() -> String {
    format!("{}{}", Ulid::new(), Ulid::new())
}

fn jwt(secret: &str) -> String {
    let header = BASE64_URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let claims = BASE64_URL_SAFE_NO_PAD.encode(br#"{"sub":"alice","exp":9999999999}"#);
    let message = format!("{header}.{claims}");
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let sig = BASE64_URL_SAFE_NO_PAD.encode(ring::hmac::sign(&key, message.as_bytes()).as_ref());
    format!("{message}.{sig}")
}

async fn connack_code(addr: SocketAddr, secret: &str) -> u8 {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut bytes = Vec::new();
    ConnectPacket::new(
        ConnectOptions::new("jwt-rotation")
            .with_clean_start(true)
            .with_authentication_method("JWT")
            .with_authentication_data(jwt(secret))
            .protocol_options,
    )
    .encode(&mut bytes)
    .unwrap();
    stream.write_all(&bytes).await.unwrap();
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    assert!(n >= 4 && buf[0] == 0x20, "not a CONNACK: {:?}", &buf[..n]);
    buf[3]
}

#[tokio::test]
async fn a_manual_reload_applies_a_rotated_jwt_key_file() {
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("jwt.key");
    let old_secret = secret();
    let new_secret = secret();
    std::fs::write(&key, &old_secret).unwrap();
    let mut config = BrokerConfig::default()
        .with_sys_topics_enabled(false)
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory));
    config.auth_config = AuthConfig::new()
        .with_jwt(JwtConfig::new(JwtAlgorithm::HS256, key.clone()))
        .with_allow_anonymous(false);
    let path = dir.path().join("broker.json");
    std::fs::write(&path, serde_json::to_string(&config).unwrap()).unwrap();

    let mut broker = MqttBroker::with_config_file(config, path).await.unwrap();
    let addr = broker.local_addr().unwrap();
    let reload = broker.manual_reload_sender().unwrap();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;

    let before_old = connack_code(addr, &old_secret).await;
    let before_new = connack_code(addr, &new_secret).await;

    std::fs::write(&key, &new_secret).unwrap();
    reload.send(()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;

    let after_new = connack_code(addr, &new_secret).await;
    handle.abort();

    assert_eq!(before_old, 0x00);
    assert_ne!(before_new, 0x00);
    assert_eq!(
        after_new, 0x00,
        "rotated JWT key not applied by manual reload"
    );
}
