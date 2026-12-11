#![cfg(feature = "broker")]

use mqtt5::broker::config::StorageConfig;
use mqtt5::broker::{BrokerConfig, MqttBroker};
use mqtt5::ConnectOptions;
use mqtt5_protocol::packet::connect::ConnectPacket;
use mqtt5_protocol::packet::MqttPacket;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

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

fn connect_packet(client_id: &str) -> Vec<u8> {
    let options = ConnectOptions::new(client_id).with_keep_alive(Duration::ZERO);
    let mut buffer = bytes::BytesMut::new();
    ConnectPacket::new(options.protocol_options)
        .encode(&mut buffer)
        .expect("packet encodes");
    buffer.to_vec()
}

async fn connack_reason(addr: std::net::SocketAddr) -> Option<u8> {
    let mut stream = TcpStream::connect(addr).await.ok()?;
    stream.write_all(&connect_packet("late")).await.ok()?;
    let mut reply = [0u8; 4];
    tokio::time::timeout(Duration::from_millis(1500), stream.read_exact(&mut reply))
        .await
        .ok()?
        .ok()?;
    (reply[0] == 0x20).then_some(reply[3])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_reaches_connections_while_run_is_not_being_polled() {
    let mut broker = new_broker().await;
    let addr = broker.local_addr().expect("TCP listener bound");
    let mut ready = broker.ready_receiver();
    let shutdown = broker.shutdown_handle();
    let run = broker.run();
    tokio::pin!(run);
    tokio::select! {
        outcome = &mut run => panic!("run returned before shutdown: {outcome:?}"),
        became_ready = ready.wait_for(|is_ready| *is_ready) => {
            became_ready.expect("broker becomes ready");
        }
    }

    shutdown.shutdown();
    let reason = connack_reason(addr).await;

    assert_ne!(
        reason,
        Some(0x00),
        "a connection made after shutdown() was served while run() was not being polled"
    );
    tokio::time::timeout(STOP_BOUND, run)
        .await
        .expect("run returns once polled again")
        .expect("run returns cleanly");
}
