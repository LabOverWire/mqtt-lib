#![cfg(feature = "broker")]

use mqtt5::broker::config::{StorageBackend as StorageKind, StorageConfig};
use mqtt5::broker::storage::{FileBackend, QueuedMessage, StorageBackend};
use mqtt5::broker::{BrokerConfig, BrokerShutdownHandle, MqttBroker};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::{ConnectOptions, QoS, WillMessage};
use mqtt5_protocol::packet::connect::ConnectPacket;
use mqtt5_protocol::packet::MqttPacket;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

const MESSAGES: u16 = 300;
const PAYLOAD: usize = 16 * 1024;

async fn start(dir: &Path) -> Option<(SocketAddr, BrokerShutdownHandle, JoinHandle<()>)> {
    let storage = StorageConfig::new()
        .with_backend(StorageKind::File)
        .with_base_dir(dir.to_path_buf())
        .with_persistence(true);
    let config = BrokerConfig::default()
        .with_bind_address(([127, 0, 0, 1], 0))
        .with_storage(storage);
    let mut broker = MqttBroker::with_config(config).await.ok()?;
    let addr = broker.local_addr()?;
    let shutdown = broker.shutdown_handle();
    let mut ready = broker.ready_receiver();
    let run = tokio::spawn(async move { broker.run().await.expect("run") });
    ready.wait_for(|r| *r).await.ok()?;
    Some((addr, shutdown, run))
}

async fn start_as_soon_as_free(dir: &Path) -> (SocketAddr, BrokerShutdownHandle, JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(started) = start(dir).await {
                return started;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("storage directory released within 30 s")
}

async fn finish(run: JoinHandle<()>) {
    tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .expect("run returns within 60 s")
        .expect("run task");
}

fn next_packet(buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    let (mut len, mut shift, mut at) = (0usize, 0, 1);
    loop {
        let byte = *buf.get(at)?;
        len |= usize::from(byte & 0x7f) << shift;
        shift += 7;
        at += 1;
        if byte & 0x80 == 0 {
            break;
        }
    }
    if buf.len() < at + len {
        return None;
    }
    let packet = (buf[0], buf[at..at + len].to_vec());
    buf.drain(..at + len);
    Some(packet)
}

async fn read_packet(s: &mut TcpStream, buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    let mut chunk = vec![0u8; 65536];
    loop {
        if let Some(p) = next_packet(buf) {
            return Some(p);
        }
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

fn session_options(id: &str, clean: bool) -> ConnectOptions {
    ConnectOptions::new(id)
        .with_keep_alive(Duration::ZERO)
        .with_clean_start(clean)
        .with_session_expiry_interval(300)
}

async fn connect(addr: SocketAddr, id: &str, clean: bool) -> (TcpStream, Vec<u8>) {
    connect_with(addr, session_options(id, clean)).await
}

async fn connect_with(addr: SocketAddr, options: ConnectOptions) -> (TcpStream, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.expect("tcp");
    let mut out = bytes::BytesMut::new();
    ConnectPacket::new(options.protocol_options)
        .encode(&mut out)
        .expect("encode");
    s.write_all(&out).await.expect("CONNECT");
    let mut buf = Vec::new();
    let (header, _) = read_packet(&mut s, &mut buf).await.expect("CONNACK");
    assert_eq!(header, 0x20);
    (s, buf)
}

fn files(dir: &Path) -> usize {
    ["queues", "inflight"]
        .iter()
        .filter_map(|d| std::fs::read_dir(dir.join(d).join("sub")).ok())
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .count()
        })
        .sum()
}

async fn subscribe(sub: &mut TcpStream, buf: &mut Vec<u8>) {
    sub.write_all(&[0x82, 8, 0, 1, 0, 0, 2, b'a', b't', 1])
        .await
        .expect("SUBSCRIBE");
    let (header, _) = read_packet(sub, buf).await.expect("SUBACK");
    assert_eq!(header, 0x90);
}

async fn publish_all(addr: SocketAddr) -> usize {
    let (mut publisher, mut buf) = connect(addr, "pub", true).await;
    let mut acked = 0;
    for id in 1..=MESSAGES {
        let mut packet = vec![0x32, 0x87, 0x80, 0x01, 0, 2, b'a', b't'];
        packet.extend_from_slice(&id.to_be_bytes());
        packet.push(0);
        let mut payload = format!("{id:06}").into_bytes();
        payload.resize(PAYLOAD, b'p');
        packet.extend_from_slice(&payload);
        publisher.write_all(&packet).await.expect("PUBLISH");
        let (header, body) = read_packet(&mut publisher, &mut buf).await.expect("PUBACK");
        if header == 0x40 && body.get(2).copied().unwrap_or(0) < 0x80 {
            acked += 1;
        }
    }
    acked
}

async fn receive_all(stream: &mut TcpStream, buf: &mut Vec<u8>, until: usize) -> HashSet<Vec<u8>> {
    let mut seen = HashSet::new();
    while seen.len() < until {
        let Some((header, body)) = read_packet(stream, buf).await else {
            break;
        };
        if header >> 4 == 3 {
            let at = 4 + usize::from(u16::from_be_bytes([body[0], body[1]]));
            seen.insert(body[body.len() - PAYLOAD..][..6].to_vec());
            stream
                .write_all(&[0x40, 2, body[at - 2], body[at - 1]])
                .await
                .expect("PUBACK");
        }
    }
    seen
}

async fn stall_backlog_and_shut_down(dir: &Path) -> (usize, usize, TcpStream) {
    let (addr, shutdown, run) = start(dir).await.expect("broker");
    let (mut sub, mut buf) = connect(addr, "sub", true).await;
    subscribe(&mut sub, &mut buf).await;
    let acked = publish_all(addr).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    shutdown.shutdown();
    finish(run).await;
    (acked, files(dir), sub)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acknowledged_qos1_backlog_of_a_stalled_subscriber_survives_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (acked, durable_when_run_returned, sub) = stall_backlog_and_shut_down(dir.path()).await;

    drop(sub);
    let (addr, shutdown, run) = start_as_soon_as_free(dir.path()).await;
    let (mut again, mut buf) = connect(addr, "sub", false).await;
    let mut seen = HashSet::new();
    while let Some((header, body)) = read_packet(&mut again, &mut buf).await {
        if header >> 4 == 3 {
            let at = 4 + usize::from(u16::from_be_bytes([body[0], body[1]]));
            seen.insert(body[body.len() - PAYLOAD..][..6].to_vec());
            again
                .write_all(&[0x40, 2, body[at - 2], body[at - 1]])
                .await
                .expect("PUBACK");
        }
    }
    shutdown.shutdown();
    finish(run).await;

    assert_eq!(
        (acked, durable_when_run_returned, seen.len()),
        (300, 300, 300),
        "(PUBACKed, on disk when run() returned, redelivered after restart)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn broker_restarted_as_soon_as_run_returns_sees_the_whole_backlog() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (acked, _, sub) = stall_backlog_and_shut_down(dir.path()).await;
    drop(sub);

    let (addr, shutdown, run) = start_as_soon_as_free(dir.path()).await;
    let (mut again, mut buf) = connect(addr, "sub", false).await;
    let seen = receive_all(&mut again, &mut buf, usize::from(MESSAGES)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(again);
    shutdown.shutdown();
    finish(run).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert_eq!(
        (acked, seen.len(), files(dir.path())),
        (300, 300, 0),
        "(PUBACKed, delivered by the restarted broker, files left once everything was acknowledged)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_backend_holds_the_directory_until_its_queued_writes_land() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = FileBackend::new(dir.path()).await.expect("backend");
    let queue = backend.queue_handle("sub");
    for id in 0..MESSAGES {
        queue.push(QueuedMessage::new(
            PublishPacket::new("at", format!("{id:06}").into_bytes(), QoS::AtLeastOnce),
            "sub".to_string(),
            QoS::AtLeastOnce,
            None,
        ));
    }
    drop(queue);
    drop(backend);

    let began = Instant::now();
    let reopened = loop {
        if let Ok(reopened) = FileBackend::new(dir.path()).await {
            break reopened;
        }
        assert!(
            began.elapsed() < Duration::from_secs(30),
            "directory still locked"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    };
    let count = reopened.queue_handle("sub").count();

    assert_eq!(count, usize::from(MESSAGES));
}

#[test]
fn file_backend_keeps_the_directory_locked_after_its_writer_runtime_is_gone() {
    let dir = tempfile::tempdir().expect("tempdir");
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    };
    let first = runtime();
    let backend = first
        .block_on(FileBackend::new(dir.path()))
        .expect("backend");
    drop(first);

    let second = runtime();
    let opened_while_first_alive = second.block_on(FileBackend::new(dir.path())).is_ok();
    drop(backend);
    let opened_after_first_dropped = second.block_on(FileBackend::new(dir.path())).is_ok();

    assert_eq!(
        (opened_while_first_alive, opened_after_first_dropped),
        (false, true),
        "(second backend opened while the first was alive, opened after it was dropped)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_shutdown_with_a_reading_subscriber_delivers_and_returns_promptly() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (addr, shutdown, run) = start(dir.path()).await.expect("broker");
    let (mut sub, mut sub_buf) = connect(addr, "sub", true).await;
    subscribe(&mut sub, &mut sub_buf).await;
    let reader = tokio::spawn(async move {
        let seen = receive_all(&mut sub, &mut sub_buf, usize::from(MESSAGES)).await;
        (seen, sub)
    });
    let acked = publish_all(addr).await;
    let (seen, sub) = reader.await.expect("reader");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let began = Instant::now();
    shutdown.shutdown();
    finish(run).await;
    let took = began.elapsed();
    drop(sub);

    assert_eq!(
        (acked, seen.len(), files(dir.path())),
        (300, 300, 0),
        "(PUBACKed, delivered, files left)"
    );
    assert!(
        took < Duration::from_millis(500),
        "run took {took:?} to return"
    );
}

fn with_hour_long_will(options: ConnectOptions) -> ConnectOptions {
    let mut will = WillMessage::new("at", b"gone".to_vec()).with_qos(QoS::AtLeastOnce);
    will.properties.will_delay_interval = Some(3600);
    options.with_will(will)
}

async fn park_offline_subscriber(addr: SocketAddr) {
    let (mut sub, mut buf) = connect(addr, "sub", true).await;
    subscribe(&mut sub, &mut buf).await;
    sub.write_all(&[0xE0, 0]).await.expect("DISCONNECT");
    assert!(read_packet(&mut sub, &mut buf).await.is_none());
}

async fn redelivered_wills(dir: &Path) -> usize {
    let (addr, shutdown, run) = start_as_soon_as_free(dir).await;
    let (mut again, mut buf) = connect(addr, "sub", false).await;
    let mut wills = 0;
    while let Some((header, body)) = read_packet(&mut again, &mut buf).await {
        if header >> 4 == 3 && body.ends_with(b"gone") {
            wills += 1;
            let at = 4 + usize::from(u16::from_be_bytes([body[0], body[1]]));
            again
                .write_all(&[0x40, 2, body[at - 2], body[at - 1]])
                .await
                .expect("PUBACK");
        }
    }
    shutdown.shutdown();
    finish(run).await;
    wills
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_will_pending_at_shutdown_reaches_the_offline_subscriber_queue() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (addr, shutdown, run) = start(dir.path()).await.expect("broker");
    park_offline_subscriber(addr).await;
    let (departing, _) = connect_with(addr, with_hour_long_will(session_options("w", true))).await;

    let began = Instant::now();
    shutdown.shutdown();
    finish(run).await;
    let took = began.elapsed();
    let queued_when_run_returned = files(dir.path());
    drop(departing);

    assert!(
        queued_when_run_returned == 1 && took < Duration::from_secs(10),
        "will files on disk when run() returned {queued_when_run_returned}, run took {took:?}"
    );
    assert_eq!(
        redelivered_wills(dir.path()).await,
        1,
        "will delivered after restart"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_delayed_will_cancelled_by_a_reconnect_is_not_published_at_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (addr, shutdown, run) = start(dir.path()).await.expect("broker");
    park_offline_subscriber(addr).await;
    let (departing, _) = connect_with(addr, with_hour_long_will(session_options("w", true))).await;
    drop(departing);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (returned, _) = connect(addr, "w", false).await;

    shutdown.shutdown();
    finish(run).await;
    let queued_when_run_returned = files(dir.path());
    drop(returned);

    assert_eq!(
        (
            queued_when_run_returned,
            redelivered_wills(dir.path()).await
        ),
        (0, 0),
        "(will on disk when run() returned, will delivered after restart)"
    );
}
