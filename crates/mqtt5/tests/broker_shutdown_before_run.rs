#![cfg(feature = "broker")]

use mqtt5::broker::config::StorageConfig;
use mqtt5::broker::{BrokerConfig, MqttBroker};
use std::time::Duration;

const STOP_BOUND: Duration = Duration::from_secs(3);

async fn new_broker() -> MqttBroker {
    let config = BrokerConfig::default()
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_storage(StorageConfig::new().with_persistence(false));
    MqttBroker::with_config(config).await.expect("broker binds")
}

#[tokio::test]
async fn handle_shutdown_before_spawned_run_is_polled_stops_broker() {
    let mut broker = new_broker().await;
    let shutdown = broker.shutdown_handle();
    let run = tokio::spawn(async move { broker.run().await });

    shutdown.shutdown();

    let outcome = tokio::time::timeout(STOP_BOUND, run)
        .await
        .expect("broker stops after a shutdown sent before run() was polled");
    outcome
        .expect("run task does not panic")
        .expect("run returns cleanly");
}

#[tokio::test]
async fn broker_shutdown_before_run_stops_broker() {
    let mut broker = new_broker().await;

    broker.shutdown();

    tokio::time::timeout(STOP_BOUND, broker.run())
        .await
        .expect("run returns after a shutdown requested before it started")
        .expect("run returns cleanly");
}

#[tokio::test]
async fn handle_shutdown_after_broker_ready_stops_broker() {
    let mut broker = new_broker().await;
    let shutdown = broker.shutdown_handle();
    let mut ready = broker.ready_receiver();
    let run = tokio::spawn(async move { broker.run().await });
    ready
        .wait_for(|is_ready| *is_ready)
        .await
        .expect("broker becomes ready");

    shutdown.shutdown();

    tokio::time::timeout(STOP_BOUND, run)
        .await
        .expect("broker stops after a shutdown sent while running")
        .expect("run task does not panic")
        .expect("run returns cleanly");
}
