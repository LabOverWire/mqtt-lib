#![cfg(feature = "broker")]

use mqtt5::broker::bridge::manager::BridgeManager;
use mqtt5::broker::bridge::{BridgeConfig, BridgeDirection};
use mqtt5::broker::config::StorageBackend;
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{BrokerConfig, MqttBroker, StorageConfig};
use mqtt5::time::Duration;
use mqtt5::QoS;
use std::net::SocketAddr;
use std::sync::Arc;

fn free_port() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reloading_a_bridge_leaves_no_temp_state_files() {
    let mut remote = MqttBroker::with_config(
        BrokerConfig::default()
            .with_bind_address(free_port())
            .with_storage(StorageConfig {
                backend: StorageBackend::Memory,
                enable_persistence: true,
                ..Default::default()
            }),
    )
    .await
    .unwrap();
    let remote_addr = remote.local_addr().unwrap();
    let remote_shutdown = remote.shutdown_handle();
    let remote_task = tokio::spawn(async move {
        let _ = remote.run().await;
    });
    let dir = tempfile::tempdir().unwrap();
    let manager =
        BridgeManager::new(Arc::new(MessageRouter::new())).with_state_dir(dir.path().to_path_buf());
    let config = || {
        let mut bridge = BridgeConfig::new("reloaded", remote_addr.to_string());
        for index in 0..20 {
            bridge = bridge.add_topic(format!("t{index}/#"), BridgeDirection::In, QoS::AtLeastOnce);
        }
        bridge.initial_reconnect_delay = Duration::from_millis(10);
        bridge.first_retry_delay = Duration::from_millis(10);
        bridge
    };
    manager.add_bridge(config()).unwrap();
    for round in 0..300u64 {
        tokio::time::sleep(Duration::from_millis(round % 40)).await;
        manager.reload_bridge(config()).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    manager.stop_all().await.unwrap();
    let files: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    remote_shutdown.shutdown();
    let _ = tokio::time::timeout(Duration::from_secs(5), remote_task).await;
    let temps: Vec<&String> = files.iter().filter(|name| name.contains(".tmp.")).collect();
    assert!(
        temps.is_empty(),
        "{} temp state files left behind after reloads: {:?}",
        temps.len(),
        temps.iter().take(5).collect::<Vec<_>>()
    );
}
