#![cfg(feature = "broker")]

mod bind_retry;

use mqtt5::broker::bridge::{BridgeConfig, BridgeConnection, BridgeDirection};
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{BrokerConfig, MqttBroker, StorageConfig};
use mqtt5::time::Duration;
use mqtt5::{MqttClient, QoS};
use mqtt5_protocol::packet::publish::PublishPacket;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

const PUBLISH: u8 = 3;
const PUBREC: u8 = 5;
const LARGE_PAYLOAD: usize = 32 * 1024 * 1024;
const PUBREC_HELD_AFTER_PROBE: Duration = Duration::from_millis(700);
const CONGESTION_AFTER_PUBREC: Duration = Duration::from_millis(600);

async fn broker_with(receive_maximum: u16) -> SocketAddr {
    let config = BrokerConfig::default()
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_storage(StorageConfig::new().with_persistence(false))
        .with_server_receive_maximum(receive_maximum);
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

#[derive(Default)]
struct Congestion {
    probed: Notify,
    cleared: Notify,
}

async fn congested_proxy(upstream: SocketAddr, congestion: Arc<Congestion>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let Ok((client, _)) = listener.accept().await else {
            return;
        };
        let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
            return;
        };
        let (mut client_read, mut client_write) = client.into_split();
        let (mut server_read, mut server_write) = server.into_split();
        let upward = Arc::clone(&congestion);
        tokio::spawn(async move {
            let mut pending = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut congested = false;
            loop {
                while let Some((packet_type, total)) = complete_frame(&pending) {
                    let frame: Vec<u8> = pending.drain(..total).collect();
                    if server_write.write_all(&frame).await.is_err() {
                        return;
                    }
                    if packet_type == PUBLISH && !congested {
                        congested = true;
                        upward.cleared.notified().await;
                    }
                }
                match client_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => pending.extend_from_slice(&buf[..n]),
                }
            }
            let _ = server_write.write_all(&pending).await;
            let _ = server_write.shutdown().await;
        });
        let mut pending = Vec::new();
        let mut held = false;
        let mut buf = vec![0u8; 4096];
        while let Ok(n) = server_read.read(&mut buf).await {
            if n == 0 {
                break;
            }
            pending.extend_from_slice(&buf[..n]);
            while let Some((packet_type, total)) = complete_frame(&pending) {
                let frame: Vec<u8> = pending.drain(..total).collect();
                if packet_type == PUBREC && !held {
                    held = true;
                    congestion.probed.notified().await;
                    tokio::time::sleep(PUBREC_HELD_AFTER_PROBE).await;
                    if client_write.write_all(&frame).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(CONGESTION_AFTER_PUBREC).await;
                    congestion.cleared.notify_one();
                    continue;
                }
                if client_write.write_all(&frame).await.is_err() {
                    return;
                }
            }
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn qos2_message_acknowledged_while_failing_back_is_delivered() {
    let primary_broker = broker_with(u16::MAX).await;
    let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let primary_port = primary_listener.local_addr().unwrap().port();
    drop(primary_listener);
    let backup_broker = broker_with(2).await;
    let congestion = Arc::new(Congestion::default());
    let backup_port = congested_proxy(backup_broker, Arc::clone(&congestion)).await;

    let received = Arc::new(Mutex::new(HashSet::new()));
    let mut subscribers = Vec::new();
    for (index, addr) in [primary_broker, backup_broker].iter().enumerate() {
        let sub = MqttClient::new(format!("pubrec-sub-{index}"));
        sub.connect(&format!("mqtt://{addr}")).await.unwrap();
        let seen = Arc::clone(&received);
        sub.subscribe("out/#", move |msg| {
            seen.lock().unwrap().insert(msg.topic.clone());
        })
        .await
        .unwrap();
        subscribers.push(sub);
    }

    let mut config = BridgeConfig::new("pubrec-failback", format!("127.0.0.1:{primary_port}"))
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
    for _ in 0..100 {
        if bridge.get_stats().await.connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!bridge.get_stats().await.on_primary);

    let listener = bind_retry::until_bound(|| TcpListener::bind(("127.0.0.1", primary_port))).await;
    let probed = Arc::clone(&congestion);
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            probed.probed.notify_one();
            tokio::spawn(async move {
                if let Ok(mut server) = tokio::net::TcpStream::connect(primary_broker).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });

    let total = 4usize;
    for i in 0..total {
        let payload = if i == 1 {
            vec![b'x'; LARGE_PAYLOAD]
        } else {
            format!("{i}").into_bytes()
        };
        let packet = PublishPacket::new(format!("out/{i}"), payload, QoS::ExactlyOnce);
        bridge.forward_message(&packet);
    }
    let mut missing: Vec<usize> = (0..total).collect();
    for _ in 0..400 {
        missing.retain(|i| !received.lock().unwrap().contains(&format!("out/{i}")));
        if missing.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stats = bridge.get_stats().await;
    let _ = bridge.stop().await;
    task.abort();
    drop(subscribers);
    assert!(stats.on_primary, "the bridge failed back: {stats:?}");
    assert!(missing.is_empty(), "lost across failback: {missing:?}");
}
