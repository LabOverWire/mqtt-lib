#![cfg(all(feature = "broker", feature = "transport-quic"))]

use mqtt5::broker::bridge::{
    BridgeConfig, BridgeDirection, BridgeManager, BridgeProtocol, BridgeStats,
};
use mqtt5::broker::router::MessageRouter;
use mqtt5::QoS;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

const DEADLINE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(10);

fn is_configuration_error(error: &str) -> bool {
    error.contains("Configuration error")
}

fn refused_primary_with_fallback(name: &str, fallback: BridgeProtocol) -> BridgeConfig {
    let mut config = BridgeConfig::new(name, "127.0.0.1:1").add_topic(
        "t/#",
        BridgeDirection::Both,
        QoS::AtMostOnce,
    );
    config.protocol = BridgeProtocol::Tcp;
    config.fallback_protocols = vec![fallback];
    config.connection_retries = 3;
    config.first_retry_delay = Duration::from_millis(200);
    config.initial_reconnect_delay = Duration::from_millis(200);
    config.max_reconnect_delay = Duration::from_millis(200);
    config.retry_jitter = false;
    config
}

fn start(config: BridgeConfig) -> (BridgeManager, String) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let name = config.name.clone();
    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
    manager.add_bridge(config).unwrap();
    (manager, name)
}

async fn stats(manager: &BridgeManager, name: &str) -> BridgeStats {
    manager.get_bridge_stats(name).await.unwrap()
}

async fn wait_for_last_error(
    manager: &BridgeManager,
    name: &str,
    accept: impl Fn(&str) -> bool,
) -> String {
    let deadline = Instant::now() + DEADLINE;
    loop {
        if let Some(error) = stats(manager, name).await.last_error {
            if accept(&error) {
                return error;
            }
        }
        assert!(
            Instant::now() < deadline,
            "bridge '{name}' did not report the expected last_error"
        );
        tokio::time::sleep(POLL).await;
    }
}

async fn last_errors_through_next_full_round(
    manager: &BridgeManager,
    name: &str,
) -> Vec<Option<String>> {
    let first_round = stats(manager, name).await.connection_attempts;
    let deadline = Instant::now() + DEADLINE;
    let mut samples = Vec::new();
    loop {
        let current = stats(manager, name).await;
        samples.push(current.last_error);
        if current.connection_attempts >= first_round + 2 {
            return samples;
        }
        assert!(
            Instant::now() < deadline,
            "bridge '{name}' did not start two more rounds"
        );
        tokio::time::sleep(POLL).await;
    }
}

async fn assert_fallback_configuration_error_stays_visible(fallback: BridgeProtocol) {
    let mut config = refused_primary_with_fallback("config-error-across-rounds", fallback);
    config.ca_file = Some("/nonexistent/bridge-config-error-across-rounds-ca.pem".to_string());
    let (manager, name) = start(config);
    wait_for_last_error(&manager, &name, is_configuration_error).await;
    let samples = last_errors_through_next_full_round(&manager, &name).await;
    manager.stop_all().await.unwrap();

    let hidden: Vec<&String> = samples
        .iter()
        .flatten()
        .filter(|error| !is_configuration_error(error))
        .collect();
    assert!(
        hidden.is_empty(),
        "{fallback:?} fallback: configuration error replaced in {} of {} samples, first: {:?}",
        hidden.len(),
        samples.len(),
        hidden.first()
    );
    assert!(samples.iter().all(Option::is_some));
}

#[tokio::test]
async fn quic_fallback_configuration_error_stays_visible_during_primary_retries() {
    assert_fallback_configuration_error_stays_visible(BridgeProtocol::Quic).await;
}

#[tokio::test]
async fn tls_fallback_configuration_error_stays_visible_during_primary_retries() {
    assert_fallback_configuration_error_stays_visible(BridgeProtocol::Tls).await;
}

#[tokio::test]
async fn control_fixed_fallback_configuration_error_is_cleared() {
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("ca.pem");
    let mut config = refused_primary_with_fallback("config-error-fixed", BridgeProtocol::Tls);
    config.ca_file = Some(ca_file.to_string_lossy().into_owned());
    let (manager, name) = start(config);
    wait_for_last_error(&manager, &name, is_configuration_error).await;

    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(&ca_file, generated.cert.pem()).unwrap();

    let error = wait_for_last_error(&manager, &name, |error| !is_configuration_error(error)).await;
    manager.stop_all().await.unwrap();
    assert!(error.contains("Connection refused"), "{error}");
}

#[tokio::test]
async fn control_network_failures_only_report_the_network_error() {
    let config = refused_primary_with_fallback("network-error-only", BridgeProtocol::Tls);
    let (manager, name) = start(config);
    wait_for_last_error(&manager, &name, |_| true).await;
    let samples = last_errors_through_next_full_round(&manager, &name).await;
    manager.stop_all().await.unwrap();

    for sample in &samples {
        let error = sample.as_deref().unwrap_or_default();
        assert!(error.contains("Connection refused"), "{error}");
    }
}

#[tokio::test]
async fn fixed_primary_configuration_error_is_replaced_by_the_next_primary_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("ca.pem");
    let mut config =
        refused_primary_with_fallback("primary-config-error-fixed", BridgeProtocol::Tcp);
    config.protocol = BridgeProtocol::Tls;
    config.connection_retries = 2;
    config.first_retry_delay = Duration::from_secs(3);
    config.ca_file = Some(ca_file.to_string_lossy().into_owned());
    let (manager, name) = start(config);
    wait_for_last_error(&manager, &name, is_configuration_error).await;
    let round = stats(&manager, &name).await.connection_attempts;

    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(&ca_file, generated.cert.pem()).unwrap();

    let deadline = Instant::now() + DEADLINE;
    while stats(&manager, &name).await.connection_attempts <= round {
        assert!(
            Instant::now() < deadline,
            "bridge '{name}' did not start another round"
        );
        tokio::time::sleep(POLL).await;
    }
    let first_attempt_deadline = Instant::now() + Duration::from_secs(1);
    let error = loop {
        let error = stats(&manager, &name).await.last_error.unwrap_or_default();
        if !is_configuration_error(&error) {
            break error;
        }
        assert!(
            Instant::now() < first_attempt_deadline,
            "fixed primary configuration error still shown after the next primary attempt: {error}"
        );
        tokio::time::sleep(POLL).await;
    };
    manager.stop_all().await.unwrap();
    assert!(error.contains("Connection refused"), "{error}");
}
