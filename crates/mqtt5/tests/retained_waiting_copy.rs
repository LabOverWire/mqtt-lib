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

async fn open_with_waiting_copy(dir: &Path, waiting_payload: &str) -> FileBackend {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.join(".storage_version"), "2").expect("version");
    std::fs::write(
        retained_dir.join("Room%2Fa.json"),
        serde_json::to_vec(&retained("Room/a", waiting_payload, 60)).expect("json"),
    )
    .expect("write");
    std::fs::create_dir(retained_dir.join(BLOCKER)).expect("blocker");
    let backend = FileBackend::new(dir).await.expect("open");
    std::fs::remove_dir(retained_dir.join(BLOCKER)).expect("unblock");
    assert!(retained_dir
        .join(".migrating")
        .join("Room%2Fa.json")
        .is_file());
    backend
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
