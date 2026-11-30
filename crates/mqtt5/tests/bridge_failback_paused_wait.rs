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
use tokio::task::JoinHandle;

const PUBREL: u8 = 6;
const TOPIC: &str = "out/0";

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

type Pumps = Arc<Mutex<Vec<JoinHandle<()>>>>;

async fn pubrel_holding_proxy(
    upstream: SocketAddr,
    release: watch::Receiver<bool>,
    pumps: Pumps,
) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                return;
            };
            let (client_read, mut client_write) = client.into_split();
            let (mut server_read, server_write) = server.into_split();
            let a = tokio::spawn(pump_holding_pubrel(
                client_read,
                server_write,
                release.clone(),
            ));
            let b = tokio::spawn(async move {
                let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
            });
            pumps.lock().unwrap().extend([a, b]);
        }
    });
    port
}

struct Scenario {
    bridge: Arc<BridgeConnection>,
    task: JoinHandle<mqtt5::broker::bridge::Result<()>>,
    deliveries: Arc<Mutex<Vec<(String, Instant)>>>,
    pumps: Pumps,
    subscribers: Vec<MqttClient>,
}

impl Scenario {
    async fn on_backup_with_primary_back(name: &str, keepalive: u16) -> Self {
        let primary_broker = broker().await;
        let primary_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary_port = primary_listener.local_addr().unwrap().port();
        drop(primary_listener);
        let backup_broker = broker().await;
        let release = watch::Sender::new(false);
        let pumps: Pumps = Arc::new(Mutex::new(Vec::new()));
        let backup_port =
            pubrel_holding_proxy(backup_broker, release.subscribe(), Arc::clone(&pumps)).await;
        std::mem::forget(release);

        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let mut subscribers = Vec::new();
        for (index, addr) in [primary_broker, backup_broker].iter().enumerate() {
            let sub = MqttClient::new(format!("{name}-sub-{index}"));
            sub.connect(&format!("mqtt://{addr}")).await.unwrap();
            let seen = Arc::clone(&deliveries);
            sub.subscribe("out/#", move |msg| {
                seen.lock()
                    .unwrap()
                    .push((msg.topic.clone(), Instant::now()));
            })
            .await
            .unwrap();
            let seen = Arc::clone(&deliveries);
            sub.subscribe("data/#", move |msg| {
                seen.lock()
                    .unwrap()
                    .push((msg.topic.clone(), Instant::now()));
            })
            .await
            .unwrap();
            subscribers.push(sub);
        }

        let mut config = BridgeConfig::new(name, format!("127.0.0.1:{primary_port}"))
            .add_topic("out/#", BridgeDirection::Out, QoS::ExactlyOnce)
            .add_topic("data/#", BridgeDirection::Out, QoS::AtLeastOnce);
        config.retry_jitter = false;
        config.connection_retries = 1;
        config.first_retry_delay = Duration::from_millis(100);
        config.initial_reconnect_delay = Duration::from_millis(200);
        config.backup_brokers = vec![format!("127.0.0.1:{backup_port}")];
        config.primary_health_check_interval = Duration::from_millis(600);
        config.keepalive = keepalive;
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
            pumps,
            subscribers,
        }
    }

    async fn wait_until<F: Fn(&mqtt5::broker::bridge::BridgeStats) -> bool>(
        &self,
        limit: Duration,
        cond: F,
    ) -> Option<Duration> {
        let start = Instant::now();
        while start.elapsed() < limit {
            if cond(&self.bridge.get_stats().await) {
                return Some(start.elapsed());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        None
    }

    fn kill_backup(&self) {
        for pump in self.pumps.lock().unwrap().drain(..) {
            pump.abort();
        }
    }

    async fn finish(self) {
        let _ = self.bridge.stop().await;
        self.task.abort();
        drop(self.subscribers);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_backup_drop_during_the_paused_wait_fails_back_at_once() {
    let scenario = Scenario::on_backup_with_primary_back("paused-drop", 20).await;
    let triggered = scenario
        .wait_until(Duration::from_secs(10), |s| s.failback_attempts >= 1)
        .await;
    assert!(triggered.is_some(), "failback was never triggered");
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let on_primary_before_kill = scenario.bridge.get_stats().await.on_primary;
    scenario.kill_backup();
    let killed = Instant::now();
    let reached = scenario
        .wait_until(Duration::from_secs(30), |s| s.on_primary)
        .await;
    scenario.finish().await;
    let latency = killed.elapsed();
    assert!(
        on_primary_before_kill || reached.is_some_and(|_| latency < Duration::from_secs(6)),
        "bridge stayed disconnected after the backup dropped: on primary after {reached:?} (+1 s)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_exchange_pauses_forwarding_once() {
    let scenario = Scenario::on_backup_with_primary_back("paused-stuck", 3).await;
    let bridge = Arc::clone(&scenario.bridge);
    let sender = tokio::spawn(async move {
        for index in 0..150u32 {
            bridge.forward_message(&PublishPacket::new(
                "data/1",
                index.to_string().into_bytes(),
                QoS::AtLeastOnce,
            ));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let started = Instant::now();
    sender.await.unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    let mut arrivals: Vec<Instant> = scenario
        .deliveries
        .lock()
        .unwrap()
        .iter()
        .filter(|(topic, _)| topic == "data/1")
        .map(|(_, at)| *at)
        .collect();
    arrivals.sort();
    let stats = scenario.bridge.get_stats().await;
    let mut gaps = Vec::new();
    let mut previous = started;
    for at in &arrivals {
        let gap = at.duration_since(previous);
        if gap > Duration::from_millis(1000) {
            gaps.push(gap);
        }
        previous = *at;
    }
    let paused: Duration = gaps.iter().sum();
    scenario.finish().await;
    assert_eq!(
        arrivals.len(),
        150,
        "every QoS 1 message reaches the backup"
    );
    assert!(
        gaps.len() <= 1,
        "forwarding paused {} times for {paused:?} in all, with {} failback attempts",
        gaps.len(),
        stats.failback_attempts
    );
}
