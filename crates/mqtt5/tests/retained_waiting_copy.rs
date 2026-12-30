#![cfg(feature = "broker")]

use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{FileBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const BLOCKER: &str = "%52oom%2Fa.json";

fn retained(topic: &str, payload: &str, age_secs: u64) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, payload.as_bytes().to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    let mut message = RetainedMessage::new(packet);
    message.stored_at_secs -= age_secs;
    message
}

fn expiring(topic: &str, payload: &str, age_secs: u64, interval_secs: u32) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, payload.as_bytes().to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    packet.properties.set_message_expiry_interval(interval_secs);
    let mut message = RetainedMessage::new(packet);
    message.stored_at_secs -= age_secs;
    message
}

fn write_json(path: &Path, message: &RetainedMessage) {
    std::fs::write(path, serde_json::to_vec(message).expect("json")).expect("write");
}

fn payload(message: &RetainedMessage) -> String {
    String::from_utf8_lossy(&message.payload).to_string()
}

async fn served(backend: &FileBackend) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = backend
        .get_retained_messages("#")
        .await
        .expect("read")
        .into_iter()
        .map(|(topic, message)| (topic, payload(&message)))
        .collect();
    out.sort();
    out
}

async fn open_blocked(dir: &Path, legacy: &[(&str, RetainedMessage)]) -> FileBackend {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.join(".storage_version"), "2").expect("version");
    for (filename, message) in legacy {
        write_json(&retained_dir.join(filename), message);
    }
    std::fs::create_dir(retained_dir.join(BLOCKER)).expect("blocker");
    let backend = FileBackend::new(dir).await.expect("open");
    for (filename, _) in legacy {
        assert!(retained_dir.join(".migrating").join(filename).is_file());
    }
    backend
}

async fn open_with_waiting_copy(dir: &Path, waiting_payload: &str) -> FileBackend {
    let backend = open_blocked(
        dir,
        &[("Room%2Fa.json", retained("Room/a", waiting_payload, 60))],
    )
    .await;
    std::fs::remove_dir(dir.join("retained").join(BLOCKER)).expect("unblock");
    backend
}

async fn single(backend: &FileBackend) -> Vec<(String, String)> {
    backend
        .get_retained_message("Room/a")
        .await
        .expect("get")
        .map(|message| ("Room/a".to_string(), payload(&message)))
        .into_iter()
        .collect()
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

#[tokio::test]
async fn single_topic_get_serves_waiting_copy() {
    let dir = tempfile::tempdir().expect("dir");
    let backend = open_with_waiting_copy(dir.path(), "waiting").await;
    let all = served(&backend).await;
    let one = backend
        .get_retained_message("Room/a")
        .await
        .expect("get")
        .map(|message| payload(&message));
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, vec![("Room/a".to_string(), "waiting".to_string())]);
    assert_eq!(one.as_deref(), Some("waiting"));
}

#[cfg(unix)]
#[tokio::test]
async fn store_over_undeletable_waiting_copy_reports_success() {
    let dir = tempfile::tempdir().expect("dir");
    let staging = dir.path().join("retained").join(".migrating");
    let backend = open_with_waiting_copy(dir.path(), "old").await;
    set_mode(&staging, 0o555);
    let stored = backend
        .store_retained_message("Room/a", retained("Room/a", "new", 0))
        .await;
    let after_store = served(&backend).await;
    let one = backend
        .get_retained_message("Room/a")
        .await
        .expect("get")
        .map(|message| payload(&message));
    backend.shutdown().await.expect("shutdown");
    set_mode(&staging, 0o755);
    assert!(stored.is_ok(), "store reported {stored:?}");
    assert_eq!(after_store, vec![("Room/a".to_string(), "new".to_string())]);
    assert_eq!(one.as_deref(), Some("new"));
}

#[cfg(unix)]
#[tokio::test]
async fn failed_remove_keeps_served_message_over_undeletable_waiting_copy() {
    let dir = tempfile::tempdir().expect("dir");
    let staging = dir.path().join("retained").join(".migrating");
    let backend = open_with_waiting_copy(dir.path(), "old").await;
    set_mode(&staging, 0o555);
    let stored = backend
        .store_retained_message("Room/a", retained("Room/a", "new", 0))
        .await;
    let before_remove = served(&backend).await;
    let removed = backend.remove_retained_message("Room/a").await;
    let after_remove = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let backend = FileBackend::new(dir.path()).await.expect("reopen");
    let restarted = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    set_mode(&staging, 0o755);
    assert_eq!(
        before_remove,
        vec![("Room/a".to_string(), "new".to_string())],
        "store reported {stored:?}"
    );
    let expected = match removed {
        Ok(()) => Vec::new(),
        Err(_) => before_remove,
    };
    assert_eq!(after_remove, expected);
    assert_eq!(restarted, expected);
}

#[cfg(unix)]
#[tokio::test]
async fn store_with_expiry_over_undeletable_waiting_copy_never_serves_the_copy_after_expiry() {
    let dir = tempfile::tempdir().expect("dir");
    let staging = dir.path().join("retained").join(".migrating");
    let backend = open_with_waiting_copy(dir.path(), "old").await;
    set_mode(&staging, 0o555);
    let stored = backend
        .store_retained_message("Room/a", expiring("Room/a", "new", 0, 1))
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    let after_expiry = served(&backend).await;
    let single_after_expiry = single(&backend).await;
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let backend = FileBackend::new(dir.path()).await.expect("reopen");
    let restarted = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    set_mode(&staging, 0o755);
    if stored.is_ok() {
        assert_eq!(after_expiry, Vec::new());
        assert_eq!(single_after_expiry, Vec::new());
        assert_eq!(restarted, Vec::new());
    }
    assert!(
        stored.is_err(),
        "store reported success over a copy it cannot outlive"
    );
}

#[tokio::test]
async fn single_topic_get_agrees_with_filter_on_tied_waiting_copies() {
    let dir = tempfile::tempdir().expect("dir");
    let first = retained("Room/a", "first", 60);
    let mut second = retained("Room/a", "second", 0);
    second.stored_at_secs = first.stored_at_secs;
    let backend = open_blocked(
        dir.path(),
        &[("Room%2Fa.json", first), ("zzz.json", second)],
    )
    .await;
    std::fs::remove_dir(dir.path().join("retained").join(BLOCKER)).expect("unblock");
    let all = served(&backend).await;
    let one = single(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all.len(), 1);
    assert_eq!(one, all);
}

#[tokio::test]
async fn single_topic_get_serves_waiting_copy_while_current_path_is_a_directory() {
    let dir = tempfile::tempdir().expect("dir");
    let backend = open_blocked(
        dir.path(),
        &[("Room%2Fa.json", retained("Room/a", "waiting", 60))],
    )
    .await;
    let all = served(&backend).await;
    let one = backend
        .get_retained_message("Room/a")
        .await
        .map(|message| message.map(|message| payload(&message)));
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, vec![("Room/a".to_string(), "waiting".to_string())]);
    assert_eq!(one.ok().flatten().as_deref(), Some("waiting"));
}

#[cfg(unix)]
#[tokio::test]
async fn single_topic_get_serves_waiting_copy_when_expired_current_cannot_be_deleted() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    let backend = open_with_waiting_copy(dir.path(), "waiting").await;
    write_json(
        &retained_dir.join(BLOCKER),
        &expiring("Room/a", "current", 30, 1),
    );
    set_mode(&retained_dir, 0o555);
    let all = served(&backend).await;
    let one = backend
        .get_retained_message("Room/a")
        .await
        .map(|message| message.map(|message| payload(&message)));
    set_mode(&retained_dir, 0o755);
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, vec![("Room/a".to_string(), "waiting".to_string())]);
    assert_eq!(one.ok().flatten().as_deref(), Some("waiting"));
}

#[tokio::test]
async fn restart_keeps_serving_live_waiting_copy_over_expired_current_file() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    let backend = open_with_waiting_copy(dir.path(), "waiting").await;
    write_json(
        &retained_dir.join(BLOCKER),
        &expiring("Room/a", "current", 30, 1),
    );
    let before = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let backend = FileBackend::new(dir.path()).await.expect("reopen");
    let restarted = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(before, vec![("Room/a".to_string(), "waiting".to_string())]);
    assert_eq!(restarted, before);
}
