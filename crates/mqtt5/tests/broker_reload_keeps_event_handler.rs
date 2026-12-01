#![cfg(feature = "broker")]

use mqtt5::broker::config::{StorageBackend, StorageConfig};
use mqtt5::broker::{BrokerConfig, BrokerEventHandler, ClientConnectEvent, MqttBroker};
use mqtt5::packet::connack::ConnAckPacket;
use mqtt5::packet::connect::ConnectPacket;
use mqtt5::packet::{MqttPacket, Packet};
use mqtt5::protocol::v5::reason_codes::ReasonCode;
use mqtt5::transport::packet_io::read_packet_from_stream;
use mqtt5::types::ConnectOptions;
use std::future::Future;
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

struct Counter(Arc<AtomicUsize>);

impl BrokerEventHandler for Counter {
    fn on_client_connect<'a>(
        &'a self,
        event: ClientConnectEvent,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        tracing::debug!(client_id = %event.client_id, "connect seen");
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

async fn connack(addr: SocketAddr, client_id: &str) -> (ConnAckPacket, TcpStream) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut bytes = Vec::new();
    ConnectPacket::new(ConnectOptions::new(client_id).protocol_options)
        .encode(&mut bytes)
        .unwrap();
    stream.write_all(&bytes).await.unwrap();
    let mut buffer = bytes::BytesMut::new();
    match tokio::time::timeout(
        Duration::from_secs(5),
        read_packet_from_stream(&mut stream, 5, &mut buffer, 1 << 20),
    )
    .await
    {
        Ok(Ok(Packet::ConnAck(connack))) => (connack, stream),
        other => panic!("expected CONNACK, got {other:?}"),
    }
}

fn config() -> BrokerConfig {
    BrokerConfig::default()
        .with_sys_topics_enabled(false)
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().unwrap())
        .with_storage(StorageConfig::default().with_backend(StorageBackend::Memory))
}

fn write_config(path: &Path, config: &BrokerConfig) {
    std::fs::write(path, serde_json::to_string(config).unwrap()).unwrap();
}

async fn wait_for_count(count: &AtomicUsize, expected: usize) -> usize {
    let deadline = Instant::now() + Duration::from_secs(2);
    while count.load(Ordering::SeqCst) < expected && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    count.load(Ordering::SeqCst)
}

struct Running {
    addr: SocketAddr,
    reload: mpsc::Sender<()>,
    handle: JoinHandle<()>,
    count: Arc<AtomicUsize>,
}

async fn start(path: &Path) -> Running {
    write_config(path, &config());
    let count = Arc::new(AtomicUsize::new(0));
    let initial = config().with_event_handler(Arc::new(Counter(Arc::clone(&count))));
    let mut broker = MqttBroker::with_config_file(initial, path.to_path_buf())
        .await
        .unwrap();
    let addr = broker.local_addr().unwrap();
    let reload = broker.manual_reload_sender().unwrap();
    let handle = tokio::spawn(async move {
        if let Err(e) = broker.run().await {
            tracing::error!("broker stopped: {e}");
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    Running {
        addr,
        reload,
        handle,
        count,
    }
}

async fn connects_seen_after_manual_reload(change_file: bool) -> (usize, usize) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let running = start(&path).await;

    let (before_connack, before_stream) = connack(running.addr, "before").await;
    assert_eq!(before_connack.reason_code, ReasonCode::Success);
    let before = wait_for_count(&running.count, 1).await;

    if change_file {
        let mut changed = config();
        changed.max_clients += 1;
        write_config(&path, &changed);
    }
    running.reload.send(()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;

    let (after_connack, after_stream) = connack(running.addr, "after").await;
    assert_eq!(after_connack.reason_code, ReasonCode::Success);
    let after = wait_for_count(&running.count, 2).await;
    drop(before_stream);
    drop(after_stream);
    running.handle.abort();
    (before, after)
}

#[tokio::test]
async fn event_handler_survives_manual_reload_of_changed_config() {
    let (before, after) = connects_seen_after_manual_reload(true).await;
    assert_eq!(before, 1, "control: handler sees the connect before reload");
    assert_eq!(after, 2, "handler sees the connect after reload");
}

#[tokio::test]
async fn control_event_handler_survives_manual_reload_of_unchanged_config() {
    let (before, after) = connects_seen_after_manual_reload(false).await;
    assert_eq!(before, 1, "control: handler sees the connect before reload");
    assert_eq!(after, 2, "handler sees the connect after reload");
}

#[tokio::test]
async fn event_handler_survives_file_watcher_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broker.json");
    let running = start(&path).await;

    let (before_connack, before_stream) = connack(running.addr, "before").await;
    assert_eq!(before_connack.reason_code, ReasonCode::Success);
    assert_eq!(
        before_connack.topic_alias_maximum(),
        Some(config().topic_alias_maximum)
    );
    assert_eq!(
        wait_for_count(&running.count, 1).await,
        1,
        "control: handler sees the connect before reload"
    );

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let mut changed = config();
    changed.topic_alias_maximum = 7;
    write_config(&path, &changed);

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut connects = 1;
    loop {
        assert!(
            Instant::now() < deadline,
            "the file watcher did not apply the changed config"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
        let (probe, probe_stream) = connack(running.addr, &format!("probe-{connects}")).await;
        assert_eq!(probe.reason_code, ReasonCode::Success);
        connects += 1;
        drop(probe_stream);
        if probe.topic_alias_maximum() == Some(7) {
            break;
        }
    }

    assert_eq!(
        wait_for_count(&running.count, connects).await,
        connects,
        "handler sees every connect, including those after the watcher reload"
    );
    drop(before_stream);
    running.handle.abort();
}
