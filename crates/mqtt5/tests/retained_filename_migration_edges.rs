#![cfg(feature = "broker")]

use mqtt5::broker::storage::{ClientSession, RetainedMessage};
use mqtt5::broker::{FileBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use sha2::{Digest, Sha256};
use std::path::Path;

fn retained(topic: &str, payload: &str) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, payload.as_bytes().to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    RetainedMessage::new(packet)
}

fn write_v1_session(dir: &Path) {
    let sessions = dir.join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions");
    let mut value =
        serde_json::to_value(ClientSession::new("legacy", true, Some(3600))).expect("json");
    value
        .as_object_mut()
        .expect("object")
        .remove("connection_token");
    std::fs::write(
        sessions.join("legacy.json"),
        serde_json::to_string(&value).expect("json"),
    )
    .expect("write");
}

async fn session_loaded(dir: &Path) -> bool {
    let backend = FileBackend::new(dir).await.expect("open");
    let found = backend.get_session("legacy").await.expect("read").is_some();
    backend.shutdown().await.expect("shutdown");
    found
}

#[tokio::test]
async fn control_version_one_dir_imports_session_file() {
    let dir = tempfile::tempdir().expect("dir");
    std::fs::create_dir_all(dir.path().join("retained")).expect("retained");
    std::fs::write(dir.path().join(".storage_version"), "1").expect("version");
    write_v1_session(dir.path());
    assert!(session_loaded(dir.path()).await);
}

#[tokio::test]
async fn unversioned_dir_with_retained_imports_session_file() {
    let dir = tempfile::tempdir().expect("dir");
    std::fs::create_dir_all(dir.path().join("retained")).expect("retained");
    std::fs::create_dir_all(dir.path().join("queues")).expect("queues");
    write_v1_session(dir.path());
    let loaded = session_loaded(dir.path()).await;
    assert!(
        loaded,
        "per-session file of an unversioned directory was not imported"
    );
}

fn hashed_name(topic: &str) -> String {
    format!("~{}.json", hex::encode(Sha256::digest(topic.as_bytes())))
}

async fn served_topics(dir: &Path) -> Vec<String> {
    let backend = FileBackend::new(dir).await.expect("open");
    let mut topics: Vec<String> = backend
        .get_retained_messages("#")
        .await
        .expect("read")
        .into_iter()
        .map(|(topic, _)| topic)
        .collect();
    backend.shutdown().await.expect("shutdown");
    topics.sort();
    topics
}

fn write_hashed(dir: &Path, topic: &str) {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained");
    std::fs::write(dir.join(".storage_version"), "3").expect("version");
    std::fs::write(
        retained_dir.join(hashed_name(topic)),
        serde_json::to_vec(&retained(topic, "p")).expect("json"),
    )
    .expect("write");
}

#[tokio::test]
async fn control_hashed_valid_topic_is_served() {
    let dir = tempfile::tempdir().expect("dir");
    let topic = format!("{}/x", "A".repeat(80));
    write_hashed(dir.path(), &topic);
    assert_eq!(served_topics(dir.path()).await, vec![topic]);
}

#[tokio::test]
async fn hashed_file_with_invalid_topic_is_skipped() {
    let dir = tempfile::tempdir().expect("dir");
    let topic = format!("{}/+", "A".repeat(80));
    write_hashed(dir.path(), &topic);
    let served = served_topics(dir.path()).await;
    assert!(served.is_empty(), "served invalid topic {served:?}");
}

#[tokio::test]
async fn migration_does_not_overwrite_newer_file_of_the_content_topic() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained");
    std::fs::write(dir.path().join(".storage_version"), "2").expect("version");
    std::fs::write(
        retained_dir.join("Room%2Fa.json"),
        serde_json::to_vec(&{
            let mut stale = retained("room/a", "stale");
            stale.stored_at_secs -= 60;
            stale
        })
        .expect("json"),
    )
    .expect("write stale");
    std::fs::write(
        retained_dir.join("room%2Fa.json"),
        serde_json::to_vec(&retained("room/a", "fresh")).expect("json"),
    )
    .expect("write fresh");
    let names: Vec<String> = std::fs::read_dir(&retained_dir)
        .expect("ls")
        .map(|e| e.expect("e").file_name().to_string_lossy().to_string())
        .collect();
    if names.len() != 2 {
        return;
    }
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let message = backend
        .get_retained_message("room/a")
        .await
        .expect("read")
        .expect("room/a");
    backend.shutdown().await.expect("shutdown");
    let payload = String::from_utf8_lossy(&message.payload).to_string();
    assert_eq!(payload, "fresh");
}
