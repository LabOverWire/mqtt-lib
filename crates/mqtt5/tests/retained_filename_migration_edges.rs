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

fn write_v2_retained(dir: &Path, filename: &str, message: &RetainedMessage) {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained");
    std::fs::write(dir.join(".storage_version"), "2").expect("version");
    std::fs::write(
        retained_dir.join(filename),
        serde_json::to_vec(message).expect("json"),
    )
    .expect("write");
}

#[tokio::test]
async fn migration_keeps_both_topics_when_a_v2_name_equals_another_topics_hashed_name() {
    let mut missing = Vec::new();
    for i in 0..12 {
        let dir = tempfile::tempdir().expect("dir");
        let long_topic = format!("{}/x{i}", "A".repeat(70));
        let hash_like_topic = hashed_name(&long_topic)
            .trim_end_matches(".json")
            .to_string();
        let mut older = retained(&long_topic, "long");
        older.stored_at_secs -= 60;
        write_v2_retained(
            dir.path(),
            &format!("{}.json", long_topic.replace('/', "%2F")),
            &older,
        );
        write_v2_retained(
            dir.path(),
            &format!("{hash_like_topic}.json"),
            &retained(&hash_like_topic, "short"),
        );
        let mut expected = vec![long_topic, hash_like_topic];
        expected.sort();
        let served = served_topics(dir.path()).await;
        if served != expected {
            missing.push((i, served));
        }
    }
    assert!(missing.is_empty(), "topics lost in migration: {missing:?}");
}

#[tokio::test]
async fn interrupted_migration_finishes_staged_file() {
    let dir = tempfile::tempdir().expect("dir");
    write_v2_retained(dir.path(), "Done%2Fb.json", &retained("Done/b", "p"));
    let staging = dir.path().join("retained").join(".migrating");
    std::fs::create_dir_all(&staging).expect("staging");
    std::fs::write(
        staging.join("Room%2Fa.json"),
        serde_json::to_vec(&retained("Room/a", "p")).expect("json"),
    )
    .expect("write staged");
    assert_eq!(
        served_topics(dir.path()).await,
        vec!["Done/b".to_string(), "Room/a".to_string()]
    );
    let leftovers: Vec<std::path::PathBuf> = std::fs::read_dir(dir.path().join("retained"))
        .expect("ls")
        .map(|e| e.expect("e").path())
        .filter(|path| path.extension().is_none_or(|ext| ext != "json"))
        .collect();
    assert!(leftovers.is_empty(), "staged files left: {leftovers:?}");
}

async fn served_after_remove(dir: &Path, topic: &str) -> Vec<String> {
    let backend = FileBackend::new(dir).await.expect("open");
    backend
        .remove_retained_message(topic)
        .await
        .expect("remove");
    let served = backend.get_retained_messages("#").await.expect("read");
    backend.shutdown().await.expect("shutdown");
    served.into_iter().map(|(key, _)| key).collect()
}

#[tokio::test]
async fn control_old_name_of_200_bytes_is_migrated_and_removable() {
    let dir = tempfile::tempdir().expect("dir");
    let topic = format!("Room/{}", "a".repeat(200));
    write_v2_retained(
        dir.path(),
        &format!("Room%2F{}.json", "a".repeat(200)),
        &retained(&topic, "old"),
    );
    assert!(served_after_remove(dir.path(), &topic).await.is_empty());
}

#[tokio::test]
async fn old_name_of_252_bytes_is_migrated_and_removable() {
    let dir = tempfile::tempdir().expect("dir");
    let topic = format!("Room/{}", "a".repeat(240));
    write_v2_retained(
        dir.path(),
        &format!("Room%2F{}.json", "a".repeat(240)),
        &retained(&topic, "old"),
    );
    let served = served_after_remove(dir.path(), &topic).await;
    assert!(served.is_empty(), "served after remove: {}", served.len());
}

#[tokio::test]
async fn merged_old_name_of_252_bytes_is_served_under_the_topic_it_holds() {
    let dir = tempfile::tempdir().expect("dir");
    let held = format!("room/{}", "a".repeat(240));
    write_v2_retained(
        dir.path(),
        &format!("Room%2F{}.json", "a".repeat(240)),
        &retained(&held, "p"),
    );
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let served = backend.get_retained_messages("#").await.expect("read");
    backend.shutdown().await.expect("shutdown");
    assert!(
        served.iter().all(|(key, message)| *key == message.topic),
        "served under a topic other than the one it holds"
    );
    assert_eq!(served.len(), 1);
}

#[tokio::test]
async fn failed_rename_keeps_the_message_served_and_retries_the_rename() {
    let dir = tempfile::tempdir().expect("dir");
    write_v2_retained(dir.path(), "Room%2Fa.json", &retained("Room/a", "p"));
    std::fs::create_dir(dir.path().join("retained").join("%52oom%2Fa.json")).expect("blocker");
    assert_eq!(served_topics(dir.path()).await, vec!["Room/a".to_string()]);
    assert!(dir
        .path()
        .join("retained")
        .join(".migrating")
        .join("Room%2Fa.json")
        .is_file());
    std::fs::remove_dir(dir.path().join("retained").join("%52oom%2Fa.json")).expect("unblock");
    assert_eq!(served_topics(dir.path()).await, vec!["Room/a".to_string()]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".storage_version")).expect("version"),
        "3"
    );
    assert!(dir
        .path()
        .join("retained")
        .join("%52oom%2Fa.json")
        .is_file());
    assert!(!dir.path().join("retained").join(".migrating").exists());
}

async fn session_expiry(dir: &Path, id: &str) -> Option<Option<u32>> {
    let backend = FileBackend::new(dir).await.expect("open");
    let found = backend
        .get_session(id)
        .await
        .expect("read")
        .map(|session| session.expiry_interval);
    backend.shutdown().await.expect("shutdown");
    found
}

async fn write_log_with_stale_session_files(dir: &Path) {
    let backend = FileBackend::new(dir).await.expect("open");
    for id in ["kept", "gone"] {
        backend
            .store_session(ClientSession::new(id, true, Some(9000)))
            .await
            .expect("store");
    }
    backend.remove_session("gone").await.expect("remove");
    backend.shutdown().await.expect("shutdown");
    for id in ["kept", "gone"] {
        std::fs::write(
            dir.join("sessions").join(format!("{id}.json")),
            serde_json::to_vec(&ClientSession::new(id, true, Some(5))).expect("json"),
        )
        .expect("write stale");
    }
}

#[tokio::test]
async fn control_versioned_log_wins_over_stale_session_files() {
    let dir = tempfile::tempdir().expect("dir");
    write_log_with_stale_session_files(dir.path()).await;
    assert_eq!(session_expiry(dir.path(), "kept").await, Some(Some(9000)));
    assert_eq!(session_expiry(dir.path(), "gone").await, None);
}

#[tokio::test]
async fn unversioned_dir_with_session_log_keeps_log_over_stale_session_files() {
    let dir = tempfile::tempdir().expect("dir");
    write_log_with_stale_session_files(dir.path()).await;
    std::fs::remove_file(dir.path().join(".storage_version")).expect("remove version");
    let kept = session_expiry(dir.path(), "kept").await;
    let gone = session_expiry(dir.path(), "gone").await;
    assert_eq!((kept, gone), (Some(Some(9000)), None));
}
