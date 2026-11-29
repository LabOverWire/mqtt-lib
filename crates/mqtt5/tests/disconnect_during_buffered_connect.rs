#![cfg(all(feature = "broker", feature = "transport-websocket"))]

use mqtt5::broker::config::{BrokerConfig, StorageBackend, StorageConfig, WebSocketConfig};
use mqtt5::broker::MqttBroker;
use mqtt5::{ConnectOptions, Message, MqttClient, WillMessage};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PAUSE: Duration = Duration::from_secs(3);

async fn broker() -> (SocketAddr, SocketAddr, tokio::task::JoinHandle<()>) {
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory))
        .with_websocket(
            WebSocketConfig::new()
                .with_bind_address(([127, 0, 0, 1], 0))
                .with_path("/mqtt")
                .with_tls(false),
        );
    let mut broker = MqttBroker::with_config(config).await.unwrap();
    let tcp = broker.local_addr().unwrap();
    let ws = broker.ws_local_addr().unwrap();
    let mut ready = broker.ready_receiver();
    let handle = tokio::spawn(async move {
        let _ = broker.run().await;
    });
    ready.wait_for(|&v| v).await.unwrap();
    (tcp, ws, handle)
}

async fn stalling_proxy(
    upstream: SocketAddr,
    reads_before_stall: usize,
) -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let forwarded = Arc::new(AtomicUsize::new(0));
    let counting = Arc::clone(&forwarded);
    tokio::spawn(async move {
        while let Ok((downstream, _)) = listener.accept().await {
            let counting = Arc::clone(&counting);
            tokio::spawn(async move {
                let Ok(up) = TcpStream::connect(upstream).await else {
                    return;
                };
                let (mut down_read, mut down_write) = downstream.into_split();
                let (mut up_read, mut up_write) = up.into_split();
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut up_read, &mut down_write).await;
                });
                let mut buffer = vec![0u8; 65536];
                let mut reads = 0;
                loop {
                    if reads == reads_before_stall {
                        tokio::time::sleep(PAUSE).await;
                    }
                    let Ok(read) = down_read.read(&mut buffer).await else {
                        break;
                    };
                    if read == 0 {
                        break;
                    }
                    reads += 1;
                    counting.fetch_add(read, Ordering::SeqCst);
                    if up_write.write_all(&buffer[..read]).await.is_err() {
                        break;
                    }
                }
                let _ = up_write.shutdown().await;
            });
        }
    });
    (addr, forwarded)
}

fn big_will(client_id: &str, topic: &str) -> ConnectOptions {
    let mut will = WillMessage::new(topic, b"gone".to_vec());
    will.properties.user_properties = (0..100)
        .map(|i| (format!("k{i}"), "v".repeat(60_000)))
        .collect();
    ConnectOptions::new(client_id)
        .with_will(will)
        .with_automatic_reconnect(false)
}

async fn will_watcher(addr: SocketAddr, topic: &str) -> (MqttClient, Arc<AtomicUsize>) {
    let watcher = MqttClient::new(format!(
        "buffered-connect-watcher-{}",
        topic.replace('/', "-")
    ));
    watcher.connect(&format!("mqtt://{addr}")).await.unwrap();
    let wills = Arc::new(AtomicUsize::new(0));
    let counting = Arc::clone(&wills);
    watcher
        .subscribe(topic, move |_: Message| {
            counting.fetch_add(1, Ordering::SeqCst);
        })
        .await
        .unwrap();
    (watcher, wills)
}

struct Outcome {
    wills: usize,
    connected: mqtt5::Result<()>,
    disconnected: mqtt5::Result<()>,
    forwarded_when_disconnect_called: usize,
}

async fn run(websocket: bool, topic: &str) -> Outcome {
    let (tcp, ws, broker) = broker().await;
    let (watcher, wills) = will_watcher(tcp, topic).await;
    let (upstream, reads_before_stall, scheme, path) = if websocket {
        (ws, 1, "ws", "/mqtt")
    } else {
        (tcp, 0, "mqtt", "")
    };
    let (proxy, forwarded) = stalling_proxy(upstream, reads_before_stall).await;
    let client = MqttClient::with_options(big_will(&format!("buffered-connect-{scheme}"), topic));
    let connecting = client.clone();
    let url = format!("{scheme}://{proxy}{path}");
    let connect = tokio::spawn(async move { connecting.connect(&url).await });
    tokio::time::sleep(Duration::from_millis(800)).await;
    let forwarded_when_disconnect_called = forwarded.load(Ordering::SeqCst);
    let disconnected = tokio::time::timeout(Duration::from_secs(20), client.disconnect())
        .await
        .expect("disconnect returned");
    let connected = tokio::time::timeout(Duration::from_secs(20), connect)
        .await
        .expect("connect returned")
        .unwrap();
    tokio::time::sleep(PAUSE + Duration::from_secs(2)).await;
    let received = wills.load(Ordering::SeqCst);
    watcher.disconnect().await.ok();
    broker.abort();
    Outcome {
        wills: received,
        connected,
        disconnected,
        forwarded_when_disconnect_called,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ws_disconnect_during_a_pending_connect_write_publishes_no_will() {
    let outcome = run(true, "buffered-connect/will/ws").await;
    assert_eq!(
        outcome.wills, 0,
        "will published after a graceful disconnect: connect {:?}, disconnect {:?}, bytes through proxy when disconnect was called {}",
        outcome.connected, outcome.disconnected, outcome.forwarded_when_disconnect_called
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_tcp_disconnect_during_a_pending_connect_write_publishes_no_will() {
    let outcome = run(false, "buffered-connect/will/tcp").await;
    assert_eq!(
        outcome.wills, 0,
        "will published after a graceful disconnect: connect {:?}, disconnect {:?}, bytes through proxy when disconnect was called {}",
        outcome.connected, outcome.disconnected, outcome.forwarded_when_disconnect_called
    );
}
