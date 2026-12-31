#![cfg(feature = "broker")]

use mqtt5::broker::config::{
    AuthConfig, FederatedJwtConfig, JwtIssuerConfig, JwtKeySource, StorageBackend, StorageConfig,
};
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::MqttError;
use std::net::SocketAddr;
use std::path::PathBuf;

async fn broker_with_jwks(
    port: u16,
    refresh_interval_secs: u64,
    cache_ttl_secs: u64,
) -> Result<MqttBroker, MqttError> {
    let issuer = JwtIssuerConfig::new(
        "limits",
        "https://issuer.test",
        JwtKeySource::Jwks {
            uri: format!("https://127.0.0.1:{}/jwks", port + 1),
            fallback_key_file: PathBuf::from("missing-fallback.pem"),
            refresh_interval_secs,
            cache_ttl_secs,
        },
    );
    let auth = AuthConfig::default().with_federated_jwt(FederatedJwtConfig {
        issuers: vec![issuer],
        clock_skew_secs: 60,
    });
    let config = BrokerConfig::default()
        .with_bind_address(format!("127.0.0.1:{port}").parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig {
            backend: StorageBackend::Memory,
            enable_persistence: false,
            ..Default::default()
        })
        .with_auth(auth);
    MqttBroker::with_config(config).await
}

#[tokio::test]
async fn broker_rejects_a_zero_jwks_refresh_interval() {
    let outcome = broker_with_jwks(32490, 0, 86_400).await;
    assert!(
        matches!(outcome, Err(MqttError::Configuration(_))),
        "a zero JWKS refresh interval was accepted"
    );
}

#[tokio::test]
async fn broker_rejects_a_jwks_cache_ttl_beyond_one_year() {
    let outcome = broker_with_jwks(32492, 3600, u64::MAX).await;
    assert!(
        matches!(outcome, Err(MqttError::Configuration(_))),
        "a JWKS cache TTL of u64::MAX seconds was accepted"
    );
}

#[tokio::test]
async fn broker_accepts_jwks_intervals_at_the_bounds() {
    let shortest = broker_with_jwks(32494, 1, 0).await;
    assert!(
        shortest.is_ok(),
        "1 s refresh with 0 s cache TTL: {:?}",
        shortest.err()
    );
    drop(shortest);
    let longest = broker_with_jwks(32496, 365 * 24 * 60 * 60, 365 * 24 * 60 * 60).await;
    assert!(
        longest.is_ok(),
        "365 day refresh and cache TTL: {:?}",
        longest.err()
    );
}
