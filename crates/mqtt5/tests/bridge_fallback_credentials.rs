#![cfg(feature = "broker")]

use mqtt5::broker::auth::PasswordAuthProvider;
use mqtt5::broker::bridge::{
    BridgeConfig, BridgeConnection, BridgeDirection, BridgeManager, BridgeProtocol,
};
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{BrokerConfig, BrokerShutdownHandle, MqttBroker, StorageConfig};
use mqtt5::client::MqttClient;
use mqtt5::types::ConnectOptions;
use mqtt5::QoS;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

const SETTING: &str = "allow_fallback_credentials_without_tls";
const USERNAME: &str = "bridge-user";
const TLS_HANDSHAKE: u8 = 0x16;

fn broker_config() -> BrokerConfig {
    BrokerConfig::default()
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_storage(StorageConfig::new().with_persistence(false))
}

async fn run_broker(broker: MqttBroker) -> (SocketAddr, BrokerShutdownHandle) {
    let mut broker = broker;
    let addr = broker.local_addr().unwrap();
    let shutdown = broker.shutdown_handle();
    let mut ready = broker.ready_receiver();
    tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&r| r).await.unwrap();
    (addr, shutdown)
}

async fn anonymous_broker() -> (SocketAddr, BrokerShutdownHandle) {
    run_broker(MqttBroker::with_config(broker_config()).await.unwrap()).await
}

async fn password_broker(password: &str) -> (SocketAddr, BrokerShutdownHandle) {
    let provider = PasswordAuthProvider::new();
    provider.add_user(USERNAME, password).unwrap();
    let broker = MqttBroker::with_config(broker_config())
        .await
        .unwrap()
        .with_auth_provider(Arc::new(provider));
    run_broker(broker).await
}

async fn capture_listener() -> (SocketAddr, Arc<Mutex<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&received);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let kept = Arc::clone(&kept);
            tokio::spawn(async move {
                let mut buffer = [0u8; 2048];
                while let Ok(n) = stream.read(&mut buffer).await {
                    if n == 0 {
                        break;
                    }
                    kept.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&buffer[..n]);
                    if buffer[0] == TLS_HANDSHAKE {
                        break;
                    }
                }
            });
        }
    });
    (addr, received)
}

fn contains(received: &Mutex<Vec<u8>>, needle: &[u8]) -> bool {
    received
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .windows(needle.len())
        .any(|window| window == needle)
}

fn tls_bridge_with_tcp_fallback(name: &str, remote: SocketAddr) -> BridgeConfig {
    let mut config = BridgeConfig::new(name, remote.to_string()).add_topic(
        "t/#",
        BridgeDirection::Both,
        QoS::AtLeastOnce,
    );
    config.protocol = BridgeProtocol::Tls;
    config.fallback_tcp = true;
    config.username = Some(USERNAME.to_string());
    config.initial_reconnect_delay = Duration::from_millis(100);
    config.max_reconnect_delay = Duration::from_millis(200);
    config.reconnect_delay = Duration::from_millis(100);
    config.connection_retries = 1;
    config.first_retry_delay = Duration::from_millis(50);
    config.retry_jitter = false;
    config
}

async fn connects(config: BridgeConfig) -> bool {
    let bridge = Arc::new(BridgeConnection::new(config, Arc::new(MessageRouter::new())).unwrap());
    bridge.start();
    let runner = Arc::clone(&bridge);
    let task = tokio::spawn(async move { runner.run().await });
    let mut connected = false;
    for _ in 0..200 {
        if bridge.get_stats().await.connected {
            connected = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = bridge.stop().await;
    task.abort();
    connected
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_bridge_password_is_not_sent_over_plain_tcp_fallback() {
    let (capture_addr, received) = capture_listener().await;
    let password = ulid::Ulid::new().to_string();
    let mut bridge = tls_bridge_with_tcp_fallback("tls-fallback", capture_addr);
    bridge.password = Some(password.clone());
    let mut config = broker_config();
    config.bridges.push(bridge);

    let started = MqttBroker::with_config(config).await;
    if started.is_ok() {
        for _ in 0..80 {
            if contains(&received, password.as_bytes()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    assert!(
        !contains(&received, password.as_bytes()),
        "the bridge password reached the plain TCP listener"
    );
    let Err(error) = started else {
        panic!("a broker started with a TLS bridge that falls back to plain TCP with a password");
    };
    assert!(error.to_string().contains(SETTING), "{error}");
}

#[tokio::test]
async fn encrypted_bridge_with_password_and_plain_tcp_fallback_is_refused() {
    let remote: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let mut configs = Vec::new();

    let mut fallback_tcp = tls_bridge_with_tcp_fallback("fallback-tcp", remote);
    fallback_tcp.password = Some(ulid::Ulid::new().to_string());
    configs.push(fallback_tcp);

    let mut listed = tls_bridge_with_tcp_fallback("listed-tcp", remote);
    listed.fallback_tcp = false;
    listed.fallback_protocols = vec![BridgeProtocol::Tcp];
    listed.password = Some(ulid::Ulid::new().to_string());
    configs.push(listed);

    for primary in [BridgeProtocol::Quic, BridgeProtocol::QuicSecure] {
        let mut quic = tls_bridge_with_tcp_fallback("quic-fallback", remote);
        quic.protocol = primary;
        quic.password = Some(ulid::Ulid::new().to_string());
        configs.push(quic);
    }

    for config in configs {
        let error = config.validate().unwrap_err();
        assert!(error.to_string().contains(SETTING), "{error}");
        assert!(BridgeConnection::new(config.clone(), Arc::new(MessageRouter::new())).is_err());
        let manager = BridgeManager::new(Arc::new(MessageRouter::new()));
        assert!(manager.add_bridge(config).is_err());
        assert!(manager.list_bridges().is_empty());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_allowed_tls_bridge_falls_back_and_authenticates() {
    let password = ulid::Ulid::new().to_string();
    let (addr, shutdown) = password_broker(&password).await;

    let wrong = MqttClient::with_options(
        ConnectOptions::new("wrong-password")
            .with_credentials(USERNAME, ulid::Ulid::new().to_string()),
    );
    assert!(wrong.connect(&format!("mqtt://{addr}")).await.is_err());

    let mut config = tls_bridge_with_tcp_fallback("allowed-fallback", addr);
    config.password = Some(password);
    config.allow_fallback_credentials_without_tls = true;
    assert!(config.validate().is_ok());
    assert!(connects(config).await, "the allowed TCP fallback connected");
    shutdown.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_tls_bridge_with_username_only_still_falls_back() {
    let (addr, shutdown) = anonymous_broker().await;
    let config = tls_bridge_with_tcp_fallback("username-only", addr);
    assert!(config.validate().is_ok());
    assert!(connects(config).await, "the TCP fallback connected");
    shutdown.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_plain_tcp_bridge_with_password_connects() {
    let password = ulid::Ulid::new().to_string();
    let (addr, shutdown) = password_broker(&password).await;
    let mut config = tls_bridge_with_tcp_fallback("plain-tcp", addr);
    config.protocol = BridgeProtocol::Tcp;
    config.password = Some(password);
    assert!(config.validate().is_ok());
    assert!(connects(config).await, "the plain TCP bridge connected");
    shutdown.shutdown();
}

fn parsed(extra: &str) -> BridgeConfig {
    let password = ulid::Ulid::new().to_string();
    let json = format!(
        r#"{{
            "name": "parsed",
            "client_id": "bridge-parsed",
            "remote_address": "127.0.0.1:1",
            "protocol": "tls",
            "fallback_tcp": true,
            {extra}
            "password": "{password}",
            "topics": [{{"pattern": "t/#", "direction": "both"}}]
        }}"#
    );
    serde_json::from_str(&json).unwrap()
}

#[test]
fn setting_defaults_to_false_when_absent() {
    let config = parsed("");
    assert!(!config.allow_fallback_credentials_without_tls);
    assert!(config.validate().is_err());

    let allowed = parsed(&format!(r#""{SETTING}": true,"#));
    assert!(allowed.allow_fallback_credentials_without_tls);
    assert!(allowed.validate().is_ok());
}
