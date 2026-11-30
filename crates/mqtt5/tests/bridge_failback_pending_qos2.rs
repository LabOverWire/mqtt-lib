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
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const PUBREL: u8 = 6;
const TOPIC: &str = "out/0";
const PENDING_WINDOW: Duration = Duration::from_secs(8);
const PUBREL_HELD_PAST_SETTLE_TIMEOUT: Duration = Duration::from_secs(3);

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

async fn pubrel_holding_proxy(upstream: SocketAddr, release: watch::Receiver<bool>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                return;
            };
            let (client_read, mut client_write) = client.into_split();
            let (mut server_read, server_write) = server.into_split();
            tokio::spawn(pump_holding_pubrel(
                client_read,
                server_write,
                release.clone(),
            ));
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
            });
        }
    });
    port
}

struct Scenario {
    bridge: Arc<BridgeConnection>,
    task: JoinHandle<mqtt5::broker::bridge::Result<()>>,
    deliveries: Arc<Mutex<Vec<String>>>,
    release: watch::Sender<bool>,
    subscribers: Vec<MqttClient>,
}

impl Scenario {
    async fn on_backup_with_primary_back(name: &str, release_pubrel: bool) -> Self {
        let primary_broker = broker().await;
        let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary_port = primary_listener.local_addr().unwrap().port();
        drop(primary_listener);
        let backup_broker = broker().await;
        let release = watch::Sender::new(release_pubrel);
        let backup_port = pubrel_holding_proxy(backup_broker, release.subscribe()).await;

        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let mut subscribers = Vec::new();
        for (index, addr) in [primary_broker, backup_broker].iter().enumerate() {
            let sub = MqttClient::new(format!("{name}-sub-{index}"));
            sub.connect(&format!("mqtt://{addr}")).await.unwrap();
            let seen = Arc::clone(&deliveries);
            sub.subscribe("out/#", move |msg| {
                seen.lock().unwrap().push(msg.topic.clone());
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
        config.backup_brokers = vec![format!("127.0.0.1:{backup_port}")];
        config.primary_health_check_interval = Duration::from_millis(600);
        config.keepalive = 2;
        let bridge =
            Arc::new(BridgeConnection::new(config, Arc::new(MessageRouter::new())).unwrap());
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

        let listener =
            bind_retry::until_bound(|| TcpListener::bind(("127.0.0.1", primary_port))).await;
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                tokio::spawn(async move {
                    if let Ok(mut server) = tokio::net::TcpStream::connect(primary_broker).await {
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                    }
                });
            }
        });

        bridge.forward_message(&PublishPacket::new(TOPIC, b"0".to_vec(), QoS::ExactlyOnce));

        Self {
            bridge,
            task,
            deliveries,
            release,
            subscribers,
        }
    }

    async fn wait_for_primary(&self, limit: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline {
            if self.bridge.get_stats().await.on_primary {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    fn delivered(&self) -> usize {
        self.deliveries
            .lock()
            .unwrap()
            .iter()
            .filter(|topic| topic.as_str() == TOPIC)
            .count()
    }

    async fn delivered_after(&self, limit: Duration) -> usize {
        let deadline = tokio::time::Instant::now() + limit;
        while tokio::time::Instant::now() < deadline && self.delivered() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        self.delivered()
    }

    async fn finish(self) {
        let _ = self.bridge.stop().await;
        self.task.abort();
        drop(self.subscribers);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn qos2_pending_on_the_backup_keeps_the_bridge_there() {
    let scenario = Scenario::on_backup_with_primary_back("pending-qos2-stays", false).await;

    let failed_back = scenario.wait_for_primary(PENDING_WINDOW).await;
    let stats = scenario.bridge.get_stats().await;
    let delivered_while_held = scenario.delivered();
    scenario.release.send_replace(true);
    let reached_primary = scenario.wait_for_primary(Duration::from_secs(10)).await;
    let delivered = scenario.delivered_after(Duration::from_secs(5)).await;
    scenario.finish().await;

    assert!(
        !failed_back,
        "failed back while a QoS 2 publish was pending on the backup"
    );
    assert!(stats.connected, "the backup connection was kept");
    assert!(
        stats.failback_attempts >= 2,
        "failback was retried at later health checks, attempts: {}",
        stats.failback_attempts
    );
    assert_eq!(delivered_while_held, 0);
    assert!(
        reached_primary,
        "failed back once the QoS 2 publish completed"
    );
    assert_eq!(delivered, 1, "the QoS 2 message was delivered once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failback_follows_once_a_pubrel_delayed_past_the_settle_timeout_arrives() {
    let scenario = Scenario::on_backup_with_primary_back("pending-qos2-delayed", false).await;
    let release = scenario.release.clone();
    tokio::spawn(async move {
        tokio::time::sleep(PUBREL_HELD_PAST_SETTLE_TIMEOUT).await;
        release.send_replace(true);
    });

    let on_primary = scenario.wait_for_primary(Duration::from_secs(15)).await;
    let delivered = scenario.delivered_after(Duration::from_secs(5)).await;
    scenario.finish().await;

    assert!(on_primary, "the bridge failed back");
    assert_eq!(
        delivered, 1,
        "the QoS 2 message was delivered once across failback"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failback_without_a_pending_qos2_publish_is_not_deferred() {
    let scenario = Scenario::on_backup_with_primary_back("no-pending-qos2", true).await;

    let on_primary = scenario.wait_for_primary(Duration::from_secs(10)).await;
    let attempts = scenario.bridge.get_stats().await.failback_attempts;
    let delivered = scenario.delivered_after(Duration::from_secs(5)).await;
    scenario.finish().await;

    assert!(on_primary, "the bridge failed back");
    assert_eq!(attempts, 1, "the first failback was not deferred");
    assert_eq!(delivered, 1, "the QoS 2 message was delivered once");
}
