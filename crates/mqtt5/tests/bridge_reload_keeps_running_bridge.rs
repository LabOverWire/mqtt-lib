#![cfg(feature = "broker")]

use mqtt5::broker::bridge::{
    BridgeConfig, BridgeConnection, BridgeDirection, BridgeError, BridgeManager, BridgeProtocol,
};
use mqtt5::broker::router::MessageRouter;
use mqtt5::time::Duration;
use mqtt5::QoS;
use std::sync::Arc;

const CLEAN_START_REFUSAL: &str = "Bridge sessions must persist (clean_start = false)";

fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn bridge_config(name: &str) -> BridgeConfig {
    BridgeConfig::new(name, format!("127.0.0.1:{}", closed_port())).add_topic(
        "t/#",
        BridgeDirection::Both,
        QoS::AtLeastOnce,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_with_an_invalid_config_keeps_the_running_bridge() {
    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
    let config = bridge_config("reload");
    manager.add_bridge(config.clone()).unwrap();
    let before = manager.list_bridges();

    let mut invalid = config;
    invalid.clean_start = true;
    let result = manager.reload_bridge(invalid).await;
    let after = manager.list_bridges();
    let stats = manager.get_bridge_stats("reload").await;
    manager.stop_all().await.unwrap();

    assert!(
        matches!(&result, Err(BridgeError::ConfigurationError(message)) if message.starts_with(CLEAN_START_REFUSAL)),
        "{result:?}"
    );
    assert_eq!(after, before, "the running bridge is kept");
    assert!(stats.is_some(), "the kept bridge still reports stats");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_reload_with_a_valid_config_replaces_the_running_bridge() {
    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
    manager.add_bridge(bridge_config("reload")).unwrap();

    let remote = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let replacement = BridgeConfig::new("reload", remote.local_addr().unwrap().to_string())
        .add_topic("other/#", BridgeDirection::Out, QoS::AtMostOnce);
    manager.reload_bridge(replacement).await.unwrap();

    let dialed = tokio::time::timeout(Duration::from_secs(5), remote.accept()).await;
    let bridges = manager.list_bridges();
    manager.stop_all().await.unwrap();

    assert_eq!(bridges, vec!["reload".to_string()]);
    assert!(
        matches!(dialed, Ok(Ok(_))),
        "the replacement bridge dials its new remote: {dialed:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_with_an_invalid_config_shows_the_prefix_once() {
    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
    let mut invalid = bridge_config("invalid");
    invalid.clean_start = true;

    let error = manager.add_bridge(invalid).unwrap_err().to_string();

    assert_eq!(error.matches("Configuration error").count(), 1, "{error}");
    assert!(
        error.starts_with(&format!("Configuration error: {CLEAN_START_REFUSAL}")),
        "{error}"
    );
    assert!(manager.list_bridges().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quic_certificate_without_key_shows_the_prefix_once() {
    let certificate = tempfile::NamedTempFile::new().unwrap();
    let mut config = bridge_config("quic-cert");
    config.protocol = BridgeProtocol::Quic;
    config.client_cert_file = Some(certificate.path().to_string_lossy().into_owned());

    let bridge = Arc::new(BridgeConnection::new(config, Arc::new(MessageRouter::new())).unwrap());
    bridge.start();
    let running = Arc::clone(&bridge);
    let task = tokio::spawn(async move { running.run().await });

    let mut last_error = None;
    for _ in 0..100 {
        last_error = bridge.get_stats().await.last_error;
        if last_error.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    bridge.stop().await.unwrap();
    task.abort();

    let error = last_error.unwrap();
    assert_eq!(error.matches("Configuration error").count(), 1, "{error}");
    assert!(
        error.contains("client certificate and key must be given together"),
        "{error}"
    );
}
