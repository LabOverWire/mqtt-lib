#![cfg(feature = "broker")]

use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection, BridgeManager, BridgeProtocol};
use mqtt5::broker::config::{BrokerConfig, StorageConfig, TlsConfig};
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{BrokerShutdownHandle, MqttBroker};
use mqtt5::{MqttError, QoS};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

fn cert(name: &str) -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../test_certs")
        .join(name)
        .to_string_lossy()
        .into_owned()
}

struct Remote {
    addr: SocketAddr,
    task: JoinHandle<()>,
    shutdown: BrokerShutdownHandle,
}

impl Remote {
    async fn start(require_client_cert: bool) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let tls = TlsConfig::new(
            PathBuf::from(cert("server.pem")),
            PathBuf::from(cert("server.key")),
        )
        .with_bind_address(([127, 0, 0, 1], 0));
        let tls = if require_client_cert {
            tls.with_ca_file(PathBuf::from(cert("ca.pem")))
                .with_require_client_cert(true)
        } else {
            tls
        };
        let config = BrokerConfig::default()
            .with_bind_addresses(Vec::new())
            .with_storage(StorageConfig::new().with_persistence(false))
            .with_tls(tls);
        let mut broker = MqttBroker::with_config(config).await.unwrap();
        let addr = broker.tls_local_addr().unwrap();
        let shutdown = broker.shutdown_handle();
        let task = tokio::spawn(async move {
            let _ = broker.run().await;
        });
        Self {
            addr,
            task,
            shutdown,
        }
    }

    async fn stop(self) {
        self.shutdown.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

fn tls_bridge(
    name: &str,
    protocol: BridgeProtocol,
    addr: SocketAddr,
    client_cert: bool,
    client_key: bool,
) -> BridgeConfig {
    let mut bridge = BridgeConfig::new(name, addr.to_string()).add_topic(
        "t/#",
        BridgeDirection::Both,
        QoS::AtMostOnce,
    );
    bridge.protocol = protocol;
    bridge.use_tls = true;
    bridge.tls_server_name = Some("localhost".to_string());
    bridge.ca_file = Some(cert("ca.pem"));
    bridge.client_cert_file = client_cert.then(|| cert("client.pem"));
    bridge.client_key_file = client_key.then(|| cert("client.key"));
    bridge
}

async fn outcome(manager: &BridgeManager, name: &str) -> (bool, Option<String>) {
    let mut outcome = (false, None);
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(stats) = manager.get_bridge_stats(name).await {
            outcome = (stats.connected, stats.last_error);
            if outcome.0 || outcome.1.is_some() {
                break;
            }
        }
    }
    outcome
}

fn assert_unpaired_refusal(error: &str, name: &str) {
    assert!(error.contains(&format!("'{name}'")), "{error}");
    assert!(error.contains("client_cert_file"), "{error}");
    assert!(error.contains("client_key_file"), "{error}");
}

async fn assert_refused_everywhere(name: &str, client_cert: bool, client_key: bool) {
    let remote = Remote::start(false).await;
    let bridge = tls_bridge(
        name,
        BridgeProtocol::Tls,
        remote.addr,
        client_cert,
        client_key,
    );

    match bridge.validate() {
        Err(MqttError::Configuration(error)) => assert_unpaired_refusal(&error, name),
        other => panic!("validate accepted the unpaired client auth: {other:?}"),
    }

    let mut broker_config = BrokerConfig::default()
        .with_bind_addresses(Vec::new())
        .with_storage(StorageConfig::new().with_persistence(false));
    broker_config.bridges = vec![bridge.clone()];
    match MqttBroker::with_config(broker_config).await {
        Err(error) => assert_unpaired_refusal(&error.to_string(), name),
        Ok(_) => panic!("MqttBroker::with_config accepted the unpaired client auth"),
    }

    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
    if let Err(error) = manager.add_bridge(bridge) {
        assert_unpaired_refusal(&error.to_string(), name);
    } else {
        let (connected, error) = outcome(&manager, name).await;
        panic!(
            "add_bridge accepted the unpaired client auth, connected: {connected}, error: {error:?}"
        );
    }
    assert!(manager.list_bridges().is_empty());
    assert!(manager.get_bridge_stats(name).await.is_none());

    remote.stop().await;
}

#[tokio::test]
async fn a_client_certificate_without_a_key_is_refused_before_connecting() {
    assert_refused_everywhere("lone-cert", true, false).await;
}

#[tokio::test]
async fn a_client_key_without_a_certificate_is_refused_before_connecting() {
    assert_refused_everywhere("lone-key", false, true).await;
}

#[tokio::test]
async fn control_a_certificate_and_key_together_present_the_client_certificate() {
    let remote = Remote::start(true).await;
    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));

    manager
        .add_bridge(tls_bridge(
            "no-client-auth",
            BridgeProtocol::Tls,
            remote.addr,
            false,
            false,
        ))
        .unwrap();
    let (connected, error) = outcome(&manager, "no-client-auth").await;
    assert!(
        !connected && error.is_some(),
        "the remote does not require a client certificate: connected {connected}, error {error:?}"
    );

    manager
        .add_bridge(tls_bridge(
            "paired",
            BridgeProtocol::Tls,
            remote.addr,
            true,
            true,
        ))
        .unwrap();
    let (connected, error) = outcome(&manager, "paired").await;
    assert!(connected, "{error:?}");

    manager.stop_all().await.unwrap();
    remote.stop().await;
}

#[tokio::test]
async fn control_neither_certificate_nor_key_connects_without_client_auth() {
    let remote = Remote::start(false).await;
    let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
    manager
        .add_bridge(tls_bridge(
            "anonymous",
            BridgeProtocol::Tls,
            remote.addr,
            false,
            false,
        ))
        .unwrap();
    let (connected, error) = outcome(&manager, "anonymous").await;
    assert!(connected, "{error:?}");

    manager.stop_all().await.unwrap();
    remote.stop().await;
}

#[test]
fn a_quic_bridge_with_a_lone_client_certificate_is_refused_by_validate() {
    let addr = SocketAddr::from(([127, 0, 0, 1], 14567));
    let bridge = tls_bridge("lone-quic-cert", BridgeProtocol::Quic, addr, true, false);
    match bridge.validate() {
        Err(MqttError::Configuration(error)) => assert_unpaired_refusal(&error, "lone-quic-cert"),
        other => panic!("validate accepted the unpaired client auth: {other:?}"),
    }
}
