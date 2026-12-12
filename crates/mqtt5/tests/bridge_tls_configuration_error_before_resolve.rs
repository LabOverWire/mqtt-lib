#![cfg(all(feature = "broker", feature = "transport-quic"))]

use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection, BridgeManager, BridgeProtocol};
use mqtt5::broker::router::MessageRouter;
use mqtt5::QoS;
use std::sync::Arc;
use std::time::Duration;

const MISSING_CA_FILE: &str = "/nonexistent/bridge-tls-before-resolve-ca.pem";
const MISSING_CERT_FILE: &str = "/nonexistent/bridge-tls-before-resolve-client.pem";
const MISSING_KEY_FILE: &str = "/nonexistent/bridge-tls-before-resolve-client.key";
const INVALID_PORT: &str = "127.0.0.1:99999";
const UNKNOWN_HOST: &str = "no-such-host.invalid:8883";

async fn settled_last_error(config: BridgeConfig) -> String {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let name = config.name.clone();
    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
    manager.add_bridge(config).unwrap();
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let first = manager
            .get_bridge_stats(&name)
            .await
            .and_then(|stats| stats.last_error);
        if let Some(error) = first {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let settled = manager.get_bridge_stats(&name).await.unwrap();
            manager.stop_all().await.unwrap();
            return settled.last_error.unwrap_or(error);
        }
    }
    panic!("bridge '{name}' recorded no last_error");
}

fn bridge(name: &str, address: &str, protocol: BridgeProtocol) -> BridgeConfig {
    let mut config =
        BridgeConfig::new(name, address).add_topic("t/#", BridgeDirection::Both, QoS::AtMostOnce);
    config.protocol = protocol;
    config.connection_retries = 1;
    config
}

fn missing_ca(name: &str, address: &str, protocol: BridgeProtocol) -> BridgeConfig {
    let mut config = bridge(name, address, protocol);
    config.ca_file = Some(MISSING_CA_FILE.to_string());
    config
}

fn assert_ca_configuration_error(error: &str) {
    assert!(error.contains("Configuration error"), "{error}");
    assert!(error.contains("Failed to load CA cert"), "{error}");
}

#[tokio::test]
async fn tls_invalid_port_reports_the_ca_configuration_error() {
    let error = settled_last_error(missing_ca("tls-port", INVALID_PORT, BridgeProtocol::Tls)).await;
    assert_ca_configuration_error(&error);
}

#[tokio::test]
async fn tls_unknown_host_reports_the_ca_configuration_error() {
    let error = settled_last_error(missing_ca("tls-host", UNKNOWN_HOST, BridgeProtocol::Tls)).await;
    assert_ca_configuration_error(&error);
}

#[tokio::test]
async fn tcp_with_use_tls_invalid_port_reports_the_ca_configuration_error() {
    let mut config = missing_ca("use-tls-port", INVALID_PORT, BridgeProtocol::Tcp);
    config.use_tls = true;
    let error = settled_last_error(config).await;
    assert_ca_configuration_error(&error);
}

#[tokio::test]
async fn tls_invalid_port_with_tcp_fallback_reports_the_ca_configuration_error() {
    let mut config = missing_ca("tls-port-fallback", INVALID_PORT, BridgeProtocol::Tls);
    config.fallback_tcp = true;
    let error = settled_last_error(config).await;
    assert_ca_configuration_error(&error);
}

#[tokio::test]
async fn tls_invalid_port_reports_the_client_cert_configuration_error() {
    let mut config = bridge("tls-port-client-cert", INVALID_PORT, BridgeProtocol::Tls);
    config.client_cert_file = Some(MISSING_CERT_FILE.to_string());
    config.client_key_file = Some(MISSING_KEY_FILE.to_string());
    let error = settled_last_error(config).await;
    assert!(error.contains("Configuration error"), "{error}");
    assert!(error.contains("Failed to load client cert"), "{error}");
}

#[tokio::test]
async fn control_tls_invalid_port_without_certificate_files_reports_the_address_error() {
    let error =
        settled_last_error(bridge("tls-port-valid", INVALID_PORT, BridgeProtocol::Tls)).await;
    assert!(error.contains("Invalid address"), "{error}");
}

#[tokio::test]
async fn control_tls_resolvable_address_reports_the_ca_configuration_error() {
    let error = settled_last_error(missing_ca(
        "tls-resolvable",
        "127.0.0.1:1",
        BridgeProtocol::Tls,
    ))
    .await;
    assert_ca_configuration_error(&error);
}

#[tokio::test]
async fn control_quic_invalid_port_reports_the_ca_configuration_error() {
    let error =
        settled_last_error(missing_ca("quic-port", INVALID_PORT, BridgeProtocol::Quic)).await;
    assert!(error.contains("Configuration error"), "{error}");
    assert!(error.contains(MISSING_CA_FILE), "{error}");
}
