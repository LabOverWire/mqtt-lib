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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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

const LATENCY: Duration = Duration::from_secs(3);

async fn slow_proxy(upstream: SocketAddr) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                return;
            };
            let (mut client_read, mut client_write) = client.into_split();
            let (mut server_read, mut server_write) = server.into_split();
            let (tx, mut rx) =
                tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match client_read.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx
                                .send((tokio::time::Instant::now() + LATENCY, buf[..n].to_vec()))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            });
            tokio::spawn(async move {
                while let Some((at, bytes)) = rx.recv().await {
                    tokio::time::sleep_until(at).await;
                    if server_write.write_all(&bytes).await.is_err() {
                        return;
                    }
                }
                let _ = server_write.shutdown().await;
            });
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_backup_with_steady_qos2_traffic_still_fails_back() {
    let primary_broker = broker().await;
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    drop(primary_listener);
    let backup_broker = broker().await;
    let backup_port = slow_proxy(backup_broker).await;

    let deliveries = Arc::new(Mutex::new(Vec::new()));
    let mut subscribers = Vec::new();
    for (index, addr) in [primary_broker, backup_broker].iter().enumerate() {
        let sub = MqttClient::new(format!("slow-backup-sub-{index}"));
        sub.connect(&format!("mqtt://{addr}")).await.unwrap();
        let seen = Arc::clone(&deliveries);
        sub.subscribe("out/#", move |msg| {
            seen.lock().unwrap().push(msg.topic.clone());
        })
        .await
        .unwrap();
        subscribers.push(sub);
    }

    let mut config = BridgeConfig::new("slow-backup", format!("127.0.0.1:{primary_port}"))
        .add_topic("out/#", BridgeDirection::Out, QoS::ExactlyOnce);
    config.retry_jitter = false;
    config.connection_retries = 1;
    config.first_retry_delay = Duration::from_millis(100);
    config.initial_reconnect_delay = Duration::from_millis(200);
    config.backup_brokers = vec![format!("127.0.0.1:{backup_port}")];
    config.primary_health_check_interval = Duration::from_millis(600);
    let bridge = Arc::new(BridgeConnection::new(config, Arc::new(MessageRouter::new())).unwrap());
    bridge.start();
    let running = Arc::clone(&bridge);
    let task = tokio::spawn(async move { running.run().await });
    for _ in 0..300 {
        if bridge.get_stats().await.connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!bridge.get_stats().await.on_primary);

    let mut sent = 0usize;
    let warmup = tokio::time::Instant::now();
    while warmup.elapsed() < Duration::from_secs(5) {
        bridge.forward_message(&PublishPacket::new(
            format!("out/{sent}"),
            b"x".to_vec(),
            QoS::ExactlyOnce,
        ));
        sent += 1;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let listener = bind_retry::until_bound(|| TcpListener::bind(("127.0.0.1", primary_port))).await;
    let primary = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                if let Ok(mut server) = tokio::net::TcpStream::connect(primary_broker).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });

    let start = tokio::time::Instant::now();
    let mut on_primary_at = None;
    while start.elapsed() < Duration::from_secs(20) {
        bridge.forward_message(&PublishPacket::new(
            format!("out/{sent}"),
            b"x".to_vec(),
            QoS::ExactlyOnce,
        ));
        sent += 1;
        tokio::time::sleep(Duration::from_millis(300)).await;
        if on_primary_at.is_none() && bridge.get_stats().await.on_primary {
            on_primary_at = Some(start.elapsed());
        }
    }
    let stats = bridge.get_stats().await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    let delivered = deliveries.lock().unwrap().len();
    let _ = bridge.stop().await;
    task.abort();
    primary.abort();
    drop(subscribers);
    assert!(
        on_primary_at.is_some(),
        "never failed back in 20 s of steady QoS 2 traffic; attempts {}",
        stats.failback_attempts
    );
    assert_eq!(delivered, sent, "every QoS 2 message is delivered once");
}
