#![cfg(feature = "broker")]

use mqtt5::broker::config::{BrokerConfig, StorageBackend as StorageKind, StorageConfig};
use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{FileBackend, MqttBroker, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

fn retained(topic: &str) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, topic.as_bytes().to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    RetainedMessage::new(packet)
}

fn write_v2(dir: &Path, files: &[(&str, &str)]) {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.join(".storage_version"), "2").expect("version");
    for (filename, topic) in files {
        std::fs::write(
            retained_dir.join(filename),
            serde_json::to_vec(&retained(topic)).expect("json"),
        )
        .expect("write");
    }
}

async fn loaded(dir: &Path) -> Vec<(String, String)> {
    let backend = FileBackend::new(dir).await.expect("open");
    let mut found: Vec<(String, String)> = backend
        .get_all_retained_messages()
        .await
        .expect("read")
        .into_iter()
        .map(|(key, message)| (key, message.topic.clone()))
        .collect();
    backend.shutdown().await.expect("shutdown");
    found.sort();
    found
}

#[tokio::test]
async fn control_consistent_legacy_file_keeps_key_and_topic_equal() {
    let dir = tempfile::tempdir().expect("dir");
    write_v2(dir.path(), &[("Room%2Fa.json", "Room/a")]);
    let found = loaded(dir.path()).await;
    assert!(found.iter().all(|(key, topic)| key == topic));
}

#[tokio::test]
async fn merged_legacy_file_is_served_under_the_topic_it_holds() {
    let dir = tempfile::tempdir().expect("dir");
    write_v2(dir.path(), &[("Room%2Fa.json", "room/a")]);
    let found = loaded(dir.path()).await;
    assert!(
        found.iter().all(|(key, topic)| key == topic),
        "a migrated file is keyed by one topic but holds another: {found:?}"
    );
}

async fn wire_topics_after_restart(held_topic: &str) -> (Vec<String>, Vec<String>) {
    let dir = tempfile::tempdir().expect("dir");
    write_v2(dir.path(), &[("Room%2Fa.json", held_topic)]);
    let config = BrokerConfig::default()
        .with_bind_address("127.0.0.1:0".parse::<SocketAddr>().expect("bind"))
        .with_storage(
            StorageConfig::new()
                .with_backend(StorageKind::File)
                .with_base_dir(dir.path().to_path_buf()),
        );
    let mut broker = MqttBroker::with_config(config).await.expect("broker");
    let addr = broker.local_addr().expect("addr");
    let mut ready = broker.ready_receiver();
    let shutdown = broker.shutdown_handle();
    let run = tokio::spawn(async move { broker.run().await });
    ready.wait_for(|&up| up).await.expect("ready");
    let upper = raw_publish_topics(addr, "Room/a").await;
    let lower = raw_publish_topics(addr, "room/a").await;
    shutdown.shutdown();
    run.await.expect("join").expect("run");
    (upper, lower)
}

#[tokio::test]
async fn control_consistent_legacy_file_is_delivered_to_its_subscriber() {
    let (upper, lower) = wire_topics_after_restart("Room/a").await;
    assert_eq!(upper, vec!["Room/a".to_string()]);
    assert!(lower.is_empty());
}

#[tokio::test]
async fn merged_legacy_file_is_delivered_to_the_subscriber_of_the_topic_it_holds() {
    let (upper, lower) = wire_topics_after_restart("room/a").await;
    assert_eq!(lower, vec!["room/a".to_string()], "room/a subscriber");
    assert!(
        upper.iter().all(|topic| topic == "Room/a"),
        "Room/a subscriber got {upper:?}"
    );
}

#[tokio::test]
async fn control_partially_migrated_directory_serves_each_topic_once() {
    let long_topic = "L".repeat(100);
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("dir");
    std::fs::write(dir.path().join(".storage_version"), "2").expect("version");
    {
        let backend_dir = tempfile::tempdir().expect("dir");
        let backend = FileBackend::new(backend_dir.path()).await.expect("open");
        backend
            .store_retained_message(&long_topic, retained(&long_topic))
            .await
            .expect("store");
        backend
            .store_retained_message("Done/a", retained("Done/a"))
            .await
            .expect("store");
        backend.shutdown().await.expect("shutdown");
        for entry in std::fs::read_dir(backend_dir.path().join("retained")).expect("ls") {
            let entry = entry.expect("entry");
            std::fs::copy(entry.path(), retained_dir.join(entry.file_name())).expect("copy");
        }
    }
    std::fs::write(
        retained_dir.join("Todo%2Fb.json"),
        serde_json::to_vec(&retained("Todo/b")).expect("json"),
    )
    .expect("write");
    let found = loaded(dir.path()).await;
    let mut expected = vec![
        ("Done/a".to_string(), "Done/a".to_string()),
        ("Todo/b".to_string(), "Todo/b".to_string()),
        (long_topic.clone(), long_topic.clone()),
    ];
    expected.sort();
    assert_eq!(found, expected);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".storage_version")).expect("v"),
        "3"
    );
}

async fn raw_publish_topics(addr: SocketAddr, filter: &str) -> Vec<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("tcp");
    let connect = [
        0x10, 16, 0, 4, b'M', b'Q', b'T', b'T', 5, 0x02, 0, 60, 0, 0, 3, b'r', b'a', b'w',
    ];
    stream.write_all(&connect).await.expect("connect");
    let mut subscribe = vec![
        0x82,
        u8::try_from(6 + filter.len()).expect("len"),
        0,
        1,
        0,
        0,
    ];
    subscribe.push(u8::try_from(filter.len()).expect("len"));
    subscribe.extend_from_slice(filter.as_bytes());
    subscribe.push(0);
    stream.write_all(&subscribe).await.expect("subscribe");
    let mut buffer = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
    loop {
        let mut chunk = [0u8; 1024];
        match tokio::time::timeout_at(deadline, stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => buffer.extend_from_slice(&chunk[..n]),
            _ => break,
        }
    }
    let mut topics = Vec::new();
    let mut at = 0;
    while at + 1 < buffer.len() {
        let kind = buffer[at] >> 4;
        let mut length = 0usize;
        let mut shift = 0;
        let mut index = at + 1;
        loop {
            let byte = buffer[index];
            length |= usize::from(byte & 0x7F) << shift;
            index += 1;
            shift += 7;
            if byte & 0x80 == 0 {
                break;
            }
        }
        if kind == 3 {
            let topic_len = usize::from(buffer[index]) << 8 | usize::from(buffer[index + 1]);
            topics.push(
                String::from_utf8_lossy(&buffer[index + 2..index + 2 + topic_len]).to_string(),
            );
        }
        at = index + length;
    }
    topics
}
