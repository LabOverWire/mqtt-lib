#![cfg(feature = "broker")]

mod bind_retry;

use mqtt5::broker::bridge::{BridgeConfig, BridgeConnection, BridgeDirection};
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{BrokerConfig, MqttBroker, StorageConfig};
use mqtt5::time::Duration;
use mqtt5::{MqttClient, QoS};
use mqtt5_protocol::packet::publish::PublishPacket;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpListener;
use tokio::sync::watch;

const PUBREL: u8 = 6;
const PUBREC: u8 = 5;

async fn broker() -> SocketAddr {
    let config = BrokerConfig::default()
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_storage(StorageConfig::new().with_persistence(false));
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let addr = broker.local_addr().unwrap();
    let mut ready = broker.ready_receiver();
    tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&is_ready| is_ready).await.unwrap();
    addr
}

fn complete_frame(buffer: &[u8]) -> Option<(u8, usize)> {
    let packet_type = buffer.first()? >> 4;
    let mut remaining = 0usize;
    for (index, byte) in buffer.iter().skip(1).take(4).enumerate() {
        remaining |= usize::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            let total = 2 + index + remaining;
            return (buffer.len() >= total).then_some((packet_type, total));
        }
    }
    None
}

async fn pump_holding_pubrel(
    mut client_read: OwnedReadHalf,
    mut server_write: OwnedWriteHalf,
    mut release: watch::Receiver<bool>,
) {
    let mut pending = Vec::new();
    let mut held = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if *release.borrow() && !held.is_empty() {
            if server_write.write_all(&held).await.is_err() {
                return;
            }
            held.clear();
        }
        while let Some((packet_type, total)) = complete_frame(&pending) {
            let frame: Vec<u8> = pending.drain(..total).collect();
            if packet_type == PUBREL && !*release.borrow() {
                held.extend_from_slice(&frame);
                continue;
            }
            if server_write.write_all(&frame).await.is_err() {
                return;
            }
        }
        tokio::select! {
            read = client_read.read(&mut buf) => match read {
                Ok(0) | Err(_) => break,
                Ok(n) => pending.extend_from_slice(&buf[..n]),
            },
            changed = release.changed() => {
                if changed.is_err() {
                    break;
                }
            }
        }
    }
    let _ = server_write.shutdown().await;
}

async fn pump_dropping_first_pubrec(
    mut server_read: OwnedReadHalf,
    mut client_write: OwnedWriteHalf,
    dropped: Arc<Mutex<bool>>,
) {
    let mut pending = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        while let Some((packet_type, total)) = complete_frame(&pending) {
            let frame: Vec<u8> = pending.drain(..total).collect();
            if packet_type == PUBREC {
                let mut done = dropped.lock().unwrap();
                if !*done {
                    *done = true;
                    continue;
                }
            }
            if client_write.write_all(&frame).await.is_err() {
                return;
            }
        }
        match server_read.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => pending.extend_from_slice(&buf[..n]),
        }
    }
    let _ = client_write.shutdown().await;
}

async fn proxy(upstream: SocketAddr, release: watch::Receiver<bool>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dropped = Arc::new(Mutex::new(false));
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                return;
            };
            let (client_read, client_write) = client.into_split();
            let (server_read, server_write) = server.into_split();
            tokio::spawn(pump_holding_pubrel(
                client_read,
                server_write,
                release.clone(),
            ));
            tokio::spawn(pump_dropping_first_pubrec(
                server_read,
                client_write,
                Arc::clone(&dropped),
            ));
        }
    });
    port
}

async fn run(name: &str, second_exchange: bool) -> (bool, u64, Vec<String>) {
    let primary_broker = broker().await;
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    drop(primary_listener);
    let backup_broker = broker().await;
    let release = watch::Sender::new(false);
    let backup_port = proxy(backup_broker, release.subscribe()).await;

    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let mut subscribers = Vec::new();
    for (index, addr) in [primary_broker, backup_broker].iter().enumerate() {
        let sub = MqttClient::new(format!("{name}-sub-{index}"));
        sub.connect(&format!("mqtt://{addr}")).await.unwrap();
        let seen = Arc::clone(&deliveries);
        sub.subscribe("out/#", move |msg| {
            seen.lock().unwrap().push(format!("{index}:{}", msg.topic));
        })
        .await
        .unwrap();
        subscribers.push(sub);
    }

    let mut config = BridgeConfig::new(name, format!("127.0.0.1:{primary_port}")).add_topic(
        "out/#",
        BridgeDirection::Out,
        QoS::ExactlyOnce,
    );
    config.retry_jitter = false;
    config.connection_retries = 1;
    config.first_retry_delay = Duration::from_millis(100);
    config.initial_reconnect_delay = Duration::from_millis(200);
    config.max_reconnect_delay = Duration::from_secs(2);
    config.backup_brokers = vec![format!("127.0.0.1:{backup_port}")];
    config.primary_health_check_interval = Duration::from_millis(600);
    config.keepalive = 2;
    let bridge = Arc::new(BridgeConnection::new(config, Arc::new(MessageRouter::new())).unwrap());
    bridge.start();
    let running = Arc::clone(&bridge);
    let task = tokio::spawn(async move { running.run().await });
    for _ in 0..100 {
        if bridge.get_stats().await.connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!bridge.get_stats().await.on_primary);

    bridge.forward_message(&PublishPacket::new(
        "out/a",
        b"a".to_vec(),
        QoS::ExactlyOnce,
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    if second_exchange {
        bridge.forward_message(&PublishPacket::new(
            "out/b",
            b"b".to_vec(),
            QoS::ExactlyOnce,
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    let listener = bind_retry::until_bound(|| TcpListener::bind(("127.0.0.1", primary_port))).await;
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                if let Ok(mut server) = tokio::net::TcpStream::connect(primary_broker).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });

    let start = Instant::now();
    while bridge.get_stats().await.failback_attempts < 1
        && start.elapsed() < Duration::from_secs(10)
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    release.send_replace(true);
    let released = Instant::now();
    let mut on_primary = false;
    while released.elapsed() < Duration::from_secs(30) {
        if bridge.get_stats().await.on_primary {
            on_primary = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let stats = bridge.get_stats().await;
    let _ = bridge.stop().await;
    task.abort();
    let seen = deliveries.lock().unwrap().clone();
    drop(subscribers);
    (on_primary, stats.failback_attempts, seen)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unanswered_publish_does_not_hold_the_bridge_after_the_deferred_exchange_completes() {
    let (on_primary, attempts, seen) = run("unanswered-after-deferral", true).await;
    assert!(
        on_primary,
        "bridge still on the backup 30 s after the PUBREL was released; failback attempts {attempts}, deliveries {seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unanswered_publish_alone_does_not_defer_failback() {
    let (on_primary, attempts, seen) = run("unanswered-alone", false).await;
    assert!(
        on_primary,
        "bridge still on the backup; failback attempts {attempts}, deliveries {seen:?}"
    );
}
