#![cfg(feature = "broker")]

use mqtt5::broker::storage::{ClientSession, RetainedMessage};
use mqtt5::broker::{FileBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

fn retained(topic: &str, payload: &str) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, payload.as_bytes().to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    RetainedMessage::new(packet)
}

fn write_retained(dir: &Path, version: &str, filename: &str, message: &RetainedMessage) {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained");
    std::fs::write(dir.join(".storage_version"), version).expect("version");
    std::fs::write(
        retained_dir.join(filename),
        serde_json::to_vec(message).expect("json"),
    )
    .expect("write");
}

fn block(dir: &Path, name: &str) {
    std::fs::create_dir(dir.join("retained").join(name)).expect("blocker");
}

fn unblock(dir: &Path, name: &str) {
    std::fs::remove_dir(dir.join("retained").join(name)).expect("unblock");
}

async fn served(dir: &Path) -> Vec<(String, String, String)> {
    let backend = FileBackend::new(dir).await.expect("open");
    let mut out: Vec<(String, String, String)> = backend
        .get_retained_messages("#")
        .await
        .expect("read")
        .into_iter()
        .map(|(key, m)| {
            (
                key,
                m.topic.clone(),
                String::from_utf8_lossy(&m.payload).to_string(),
            )
        })
        .collect();
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    out.sort();
    out
}

fn setup_merged(dir: &Path) {
    let mut held = retained("Room/a", "big-R");
    held.stored_at_secs -= 60;
    write_retained(dir, "2", "room%2Fa.json", &held);
}

#[tokio::test]
async fn control_merged_file_without_failure_is_served_under_its_topic() {
    let dir = tempfile::tempdir().expect("dir");
    setup_merged(dir.path());
    let got = served(dir.path()).await;
    assert!(got.iter().all(|(k, t, _)| k == t));
}

#[tokio::test]
async fn restored_merged_file_is_served_under_the_topic_it_holds() {
    let dir = tempfile::tempdir().expect("dir");
    setup_merged(dir.path());
    block(dir.path(), "%52oom%2Fa.json");
    let got = served(dir.path()).await;
    assert!(
        got.iter().all(|(k, t, _)| k == t),
        "served under a topic it does not hold"
    );
}

async fn store_then_restart(dir: &Path, blocked: bool) -> Vec<(String, String, String)> {
    setup_merged(dir);
    if blocked {
        block(dir, "%52oom%2Fa.json");
    }
    let backend = FileBackend::new(dir).await.expect("open");
    backend
        .store_retained_message("room/a", retained("room/a", "small-r"))
        .await
        .expect("store");
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    if blocked {
        unblock(dir, "%52oom%2Fa.json");
    }
    served(dir).await
}

#[tokio::test]
async fn control_runtime_write_after_complete_migration_keeps_both() {
    let dir = tempfile::tempdir().expect("dir");
    let got = store_then_restart(dir.path(), false).await;
    assert_eq!(got.len(), 2);
}

#[tokio::test]
async fn runtime_write_after_incomplete_migration_keeps_both() {
    let dir = tempfile::tempdir().expect("dir");
    let got = store_then_restart(dir.path(), true).await;
    assert_eq!(got.len(), 2, "a retained message was lost");
}

fn write_v1_session(dir: &Path, expiry: u32) {
    let sessions = dir.join("sessions");
    std::fs::create_dir_all(&sessions).expect("sessions");
    let mut value =
        serde_json::to_value(ClientSession::new("legacy", true, Some(expiry))).expect("json");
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

async fn session_after_runtime_update(blocked: bool) -> Option<Option<u32>> {
    let dir = tempfile::tempdir().expect("dir");
    write_retained(dir.path(), "1", "Room%2Fa.json", &retained("Room/a", "p"));
    if blocked {
        block(dir.path(), "%52oom%2Fa.json");
    }
    write_v1_session(dir.path(), 5);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    backend
        .store_session(ClientSession::new("legacy", true, Some(9000)))
        .await
        .expect("store");
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    write_v1_session(dir.path(), 5);
    let version = std::fs::read_to_string(dir.path().join(".storage_version")).expect("v");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let expiry = backend
        .get_session("legacy")
        .await
        .expect("read")
        .map(|s| s.expiry_interval);
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    assert_eq!(version, "3", "blocked={blocked}");
    expiry
}

#[tokio::test]
async fn control_session_update_survives_restart_after_complete_migration() {
    assert_eq!(session_after_runtime_update(false).await, Some(Some(9000)));
}

#[tokio::test]
async fn session_update_survives_restart_after_incomplete_migration() {
    assert_eq!(session_after_runtime_update(true).await, Some(Some(9000)));
}

#[tokio::test]
async fn incomplete_migration_does_not_leave_new_names_under_an_old_version() {
    let dir = tempfile::tempdir().expect("dir");
    write_retained(dir.path(), "2", "Room%2Fa.json", &retained("Room/a", "p"));
    let long = format!("Room/{}", "a".repeat(240));
    write_retained(
        dir.path(),
        "2",
        &format!("Room%2F{}.json", "a".repeat(240)),
        &retained(&long, "long"),
    );
    write_retained(dir.path(), "2", "Ärger%2Fx.json", &retained("Ärger/x", "u"));
    block(dir.path(), "%52oom%2Fa.json");
    let got = served(dir.path()).await;
    let version = std::fs::read_to_string(dir.path().join(".storage_version")).expect("v");
    let mut names: Vec<String> = std::fs::read_dir(dir.path().join("retained"))
        .expect("ls")
        .map(|e| e.expect("e").file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    assert_eq!(got.len(), 3, "names={names:?}");
    let version_three_only = names
        .iter()
        .filter(|n| n.starts_with('~') || n.starts_with("%C3"))
        .count();
    assert!(
        version == "3" || version_three_only == 0,
        "directory labelled version {version} holds {version_three_only} version 3 names"
    );
}

async fn served_after_remove(dir: &Path, blocked: bool) -> Vec<(String, String, String)> {
    setup_merged(dir);
    if blocked {
        block(dir, "%52oom%2Fa.json");
    }
    let backend = FileBackend::new(dir).await.expect("open");
    if blocked {
        unblock(dir, "%52oom%2Fa.json");
    }
    backend
        .remove_retained_message("Room/a")
        .await
        .expect("remove");
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    served(dir).await
}

#[tokio::test]
async fn control_removed_topic_stays_removed_after_complete_migration() {
    let dir = tempfile::tempdir().expect("dir");
    assert!(served_after_remove(dir.path(), false).await.is_empty());
}

#[tokio::test]
async fn removed_topic_stays_removed_after_incomplete_migration() {
    let dir = tempfile::tempdir().expect("dir");
    let got = served_after_remove(dir.path(), true).await;
    assert!(
        got.is_empty(),
        "removed retained message came back: {got:?}"
    );
}

#[cfg(unix)]
struct Mode(PathBuf, u32);

#[cfg(unix)]
impl Mode {
    fn set(path: &Path, mode: u32, restore: u32) -> Self {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
        Self(path.to_path_buf(), restore)
    }
}

#[cfg(unix)]
impl Drop for Mode {
    fn drop(&mut self) {
        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1))
            .expect("restore mode");
    }
}

async fn served_by(backend: &FileBackend) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = backend
        .get_retained_messages("#")
        .await
        .expect("read")
        .into_iter()
        .map(|(key, m)| (key, String::from_utf8_lossy(&m.payload).to_string()))
        .collect();
    out.sort();
    out
}

#[cfg(unix)]
#[tokio::test]
async fn unwritable_retained_dir_at_first_start_is_retried_and_removal_holds() {
    let dir = tempfile::tempdir().expect("dir");
    setup_merged(dir.path());
    let readonly = Mode::set(&dir.path().join("retained"), 0o555, 0o755);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    drop(readonly);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    backend
        .remove_retained_message("Room/a")
        .await
        .expect("remove");
    let got = served_by(&backend).await;
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    assert!(got.is_empty(), "removed topic still served: {got:?}");
    assert!(served(dir.path()).await.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_unmigrated_file_does_not_fail_removal_of_other_topics() {
    let dir = tempfile::tempdir().expect("dir");
    setup_merged(dir.path());
    block(dir.path(), "%52oom%2Fa.json");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let staged = dir
        .path()
        .join("retained")
        .join(".migrating")
        .join("room%2Fa.json");
    assert!(staged.is_file());
    backend
        .store_retained_message("other/t", retained("other/t", "x"))
        .await
        .expect("store");
    let unreadable = Mode::set(&staged, 0o000, 0o644);
    let removed = backend.remove_retained_message("other/t").await;
    drop(unreadable);
    backend.shutdown().await.expect("shutdown");
    assert!(removed.is_ok(), "{removed:?}");
}

#[tokio::test]
async fn expired_newer_message_does_not_bring_back_the_older_unmigrated_one() {
    let dir = tempfile::tempdir().expect("dir");
    let mut held = retained("Room/a", "old");
    held.stored_at_secs -= 60;
    write_retained(dir.path(), "2", "Room%2Fa.json", &held);
    block(dir.path(), "%52oom%2Fa.json");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    unblock(dir.path(), "%52oom%2Fa.json");
    let mut packet = PublishPacket::new("Room/a", b"new".to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    packet.properties.set_message_expiry_interval(1);
    let mut newer = RetainedMessage::new(packet);
    newer.stored_at_secs -= 10;
    backend
        .store_retained_message("Room/a", newer)
        .await
        .expect("store");
    let runtime = served_by(&backend).await;
    backend.cleanup_expired().await.expect("cleanup");
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let restarted = served(dir.path()).await;
    assert!(runtime.is_empty(), "older message came back: {runtime:?}");
    assert!(
        restarted.is_empty(),
        "older message came back: {restarted:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn session_import_runs_once_when_retained_dir_is_unwritable_at_first_start() {
    let dir = tempfile::tempdir().expect("dir");
    write_retained(dir.path(), "1", "Room%2Fa.json", &retained("Room/a", "p"));
    write_v1_session(dir.path(), 5);
    let readonly = Mode::set(&dir.path().join("retained"), 0o555, 0o755);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    backend
        .store_session(ClientSession::new("legacy", true, Some(9000)))
        .await
        .expect("store");
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    drop(readonly);
    let version = std::fs::read_to_string(dir.path().join(".storage_version")).expect("v");
    write_v1_session(dir.path(), 5);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let expiry = backend
        .get_session("legacy")
        .await
        .expect("read")
        .map(|s| s.expiry_interval);
    let got = served_by(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(version, "2");
    assert_eq!(expiry, Some(Some(9000)));
    assert_eq!(got, vec![("Room/a".to_string(), "p".to_string())]);
}
