#![cfg(all(feature = "broker", feature = "transport-quic"))]

use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection, BridgeManager, BridgeProtocol};
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{BrokerConfig, MqttBroker, StorageConfig};
use mqtt5::QoS;
use std::sync::Arc;
use std::time::Duration;

const MISSING_CA_FILE: &str = "/nonexistent/bridge-last-error-ca.pem";

async fn settled_last_error(config: BridgeConfig) -> String {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let name = config.name.clone();
    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
    manager.add_bridge(config).unwrap();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let first = manager
            .get_bridge_stats(&name)
            .await
            .and_then(|stats| stats.last_error);
        if let Some(error) = first {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let settled = manager.get_bridge_stats(&name).await.unwrap();
            manager.stop_all().await.unwrap();
            return settled.last_error.unwrap_or(error);
        }
    }
    panic!("bridge '{name}' recorded no last_error");
}

fn quic_with_missing_ca_file(name: &str, fallback_tcp: bool) -> BridgeConfig {
    let mut config = BridgeConfig::new(name, "127.0.0.1:1").add_topic(
        "t/#",
        BridgeDirection::Both,
        QoS::AtMostOnce,
    );
    config.protocol = BridgeProtocol::Quic;
    config.ca_file = Some(MISSING_CA_FILE.to_string());
    config.fallback_tcp = fallback_tcp;
    config.connection_retries = 1;
    config
}

#[tokio::test]
async fn quic_configuration_error_survives_the_tcp_fallback_error() {
    let error = settled_last_error(quic_with_missing_ca_file("quic-with-fallback", true)).await;
    assert!(error.contains("Configuration error"), "{error}");
    assert!(error.contains(MISSING_CA_FILE), "{error}");
}

#[tokio::test]
async fn control_quic_configuration_error_is_recorded_without_fallback() {
    let error = settled_last_error(quic_with_missing_ca_file("quic-without-fallback", false)).await;
    assert!(error.contains("Configuration error"), "{error}");
    assert!(error.contains(MISSING_CA_FILE), "{error}");
}

#[tokio::test]
async fn control_network_failures_on_every_attempt_report_the_last_one() {
    let mut config = BridgeConfig::new("tcp-network-only", "127.0.0.1:99999")
        .add_topic("t/#", BridgeDirection::Both, QoS::AtMostOnce)
        .add_backup_broker("127.0.0.1:1");
    config.connection_retries = 1;
    let error = settled_last_error(config).await;
    assert!(error.contains("Connection refused"), "{error}");
    assert!(!error.contains("Invalid port"), "{error}");
}

#[tokio::test]
async fn control_successful_fallback_clears_the_configuration_error() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = BrokerConfig::default()
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_storage(StorageConfig::new().with_persistence(false));
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let addr = broker.local_addr().unwrap();
    let mut ready = broker.ready_receiver();
    let broker_task = tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&is_ready| is_ready).await.unwrap();

    let mut bridge = quic_with_missing_ca_file("quic-fallback-connects", true);
    bridge.remote_address = addr.to_string();
    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
    manager.add_bridge(bridge).unwrap();
    let mut connected = None;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(stats) = manager.get_bridge_stats("quic-fallback-connects").await {
            if stats.connected {
                connected = Some(stats);
                break;
            }
        }
    }
    manager.stop_all().await.unwrap();
    broker_task.abort();
    let stats = connected.unwrap();
    assert_eq!(stats.last_error, None);
}
