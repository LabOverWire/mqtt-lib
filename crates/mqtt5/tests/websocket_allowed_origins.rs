#![cfg(all(feature = "broker", feature = "transport-websocket"))]

use mqtt5::broker::config::BrokerConfig;
use mqtt5::broker::MqttBroker;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn start(websocket_config: &str) -> SocketAddr {
    let config: BrokerConfig = serde_json::from_str(&format!(
        r#"{{"bind_addresses": ["127.0.0.1:0"],
             "storage_config": {{"enable_persistence": false}},
             "websocket_config": {websocket_config}}}"#
    ))
    .unwrap();
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let addr = broker.ws_local_addr().unwrap();
    let mut ready = broker.ready_receiver();
    tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&up| up).await.unwrap();
    addr
}

async fn upgrade_status(addr: SocketAddr, origin: Option<&str>) -> String {
    let origin_header = origin.map_or_else(String::new, |o| format!("Origin: {o}\r\n"));
    let request = format!(
        "GET /mqtt HTTP/1.1\r\nHost: 127.0.0.1\r\n{origin_header}Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: mqtt\r\n\r\n"
    );
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut head))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&head).into_owned()
}

const WITH_ORIGINS: &str = r#"{"bind_addresses": ["127.0.0.1:0"], "path": "/mqtt",
                              "allowed_origins": ["https://good.example"]}"#;

#[tokio::test]
async fn control_without_a_list_every_origin_is_accepted() {
    let addr = start(r#"{"bind_addresses": ["127.0.0.1:0"], "path": "/mqtt"}"#).await;
    assert_eq!(
        upgrade_status(addr, Some("https://evil.example")).await,
        "HTTP/1.1 101"
    );
}

#[tokio::test]
async fn an_origin_outside_the_configured_list_is_refused() {
    let addr = start(WITH_ORIGINS).await;
    assert_eq!(
        upgrade_status(addr, Some("https://evil.example")).await,
        "HTTP/1.1 403"
    );
}

#[tokio::test]
async fn a_request_without_an_origin_is_refused_when_a_list_is_configured() {
    let addr = start(WITH_ORIGINS).await;
    assert_eq!(upgrade_status(addr, None).await, "HTTP/1.1 403");
}

#[tokio::test]
async fn an_origin_in_the_configured_list_is_accepted() {
    let addr = start(WITH_ORIGINS).await;
    assert_eq!(
        upgrade_status(addr, Some("https://good.example")).await,
        "HTTP/1.1 101"
    );
}
