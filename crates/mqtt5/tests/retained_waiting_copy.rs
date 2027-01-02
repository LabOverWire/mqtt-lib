#![cfg(feature = "broker")]

use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{FileBackend, Storage, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const BLOCKER: &str = "%52oom%2Fa.json";
const LEGACY_NAME: &str = "Room_slash_a.json";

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
    assert!(stored.is_ok(), "store reported {stored:?}");
    assert_eq!(after_expiry, Vec::new());
    assert_eq!(single_after_expiry, Vec::new());
    assert_eq!(restarted, Vec::new());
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
async fn lookups_while_expired_current_cannot_be_deleted(
    current_age_secs: u64,
) -> (Vec<(String, String)>, Option<String>) {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    let backend = open_with_waiting_copy(dir.path(), "waiting").await;
    write_json(
        &retained_dir.join(BLOCKER),
        &expiring("Room/a", "current", current_age_secs, 1),
    );
    set_mode(&retained_dir, 0o555);
    let all = served(&backend).await;
    let one = backend
        .get_retained_message("Room/a")
        .await
        .map(|message| message.map(|message| payload(&message)));
    let all_after_get = served(&backend).await;
    set_mode(&retained_dir, 0o755);
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all_after_get, all);
    (all, one.expect("get"))
}

#[cfg(unix)]
#[tokio::test]
async fn older_waiting_copy_is_not_served_when_expired_current_cannot_be_deleted() {
    let (all, one) = lookups_while_expired_current_cannot_be_deleted(30).await;
    assert_eq!(all, Vec::new());
    assert_eq!(one, None);
}

#[cfg(unix)]
#[tokio::test]
async fn newer_waiting_copy_is_served_when_expired_current_cannot_be_deleted() {
    let (all, one) = lookups_while_expired_current_cannot_be_deleted(120).await;
    assert_eq!(all, vec![("Room/a".to_string(), "waiting".to_string())]);
    assert_eq!(one.as_deref(), Some("waiting"));
}

async fn served_before_and_after_restart(
    current_age_secs: u64,
) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    let backend = open_with_waiting_copy(dir.path(), "waiting").await;
    write_json(
        &retained_dir.join(BLOCKER),
        &expiring("Room/a", "current", current_age_secs, 1),
    );
    let before = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let backend = FileBackend::new(dir.path()).await.expect("reopen");
    let restarted = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    (before, restarted)
}

#[tokio::test]
async fn expired_newest_copy_leaves_topic_empty_before_and_after_restart() {
    let (before, restarted) = served_before_and_after_restart(30).await;
    assert_eq!(before, Vec::new());
    assert_eq!(restarted, Vec::new());
}

#[tokio::test]
async fn newer_waiting_copy_over_expired_current_is_served_before_and_after_restart() {
    let (before, restarted) = served_before_and_after_restart(120).await;
    assert_eq!(before, vec![("Room/a".to_string(), "waiting".to_string())]);
    assert_eq!(restarted, before);
}

#[tokio::test]
async fn expiry_sweep_removes_older_waiting_copies_of_an_expired_topic() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    let backend = open_with_waiting_copy(dir.path(), "waiting").await;
    write_json(
        &retained_dir.join(BLOCKER),
        &expiring("Room/a", "current", 30, 1),
    );
    backend.cleanup_expired().await.expect("cleanup");
    let after_sweep = served(&backend).await;
    let waiting_left = retained_dir
        .join(".migrating")
        .join("Room%2Fa.json")
        .exists();
    let current_left = retained_dir.join(BLOCKER).exists();
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let backend = FileBackend::new(dir.path()).await.expect("reopen");
    let restarted = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert!(!waiting_left, "older waiting copy kept");
    assert!(!current_left, "expired current file kept");
    assert_eq!(after_sweep, Vec::new());
    assert_eq!(restarted, Vec::new());
}

#[tokio::test]
async fn storage_never_serves_an_older_copy_after_the_newer_message_expires() {
    let dir = tempfile::tempdir().expect("dir");
    let backend = open_with_waiting_copy(dir.path(), "waiting").await;
    write_json(
        &dir.path().join("retained").join(BLOCKER),
        &expiring("Room/a", "current", 0, 2),
    );
    let storage = Storage::new(backend);
    storage.initialize().await.expect("init");
    let initially = storage.get_retained("Room/a").await.map(|m| payload(&m));
    tokio::time::sleep(std::time::Duration::from_millis(3100)).await;
    let first_after = storage.get_retained("Room/a").await.map(|m| payload(&m));
    let second_after = storage.get_retained("Room/a").await.map(|m| payload(&m));
    let matching = storage.get_retained_matching("#").await.len();
    assert_eq!(initially.as_deref(), Some("current"));
    assert_eq!(first_after, None);
    assert_eq!(second_after, None);
    assert_eq!(matching, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn failed_remove_with_tied_waiting_copies_keeps_served_message() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    let staging = retained_dir.join(".migrating");
    std::fs::create_dir_all(staging.join("Room%2Fa.json")).expect("staging blocker");
    std::fs::write(dir.path().join(".storage_version"), "2").expect("version");
    let staged = retained("Room/a", "staged", 60);
    let mut kept = retained("Room/a", "old name", 0);
    kept.stored_at_secs = staged.stored_at_secs;
    write_json(&staging.join("zzz.json"), &staged);
    write_json(&retained_dir.join("Room%2Fa.json"), &kept);
    std::fs::create_dir(retained_dir.join(BLOCKER)).expect("blocker");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    std::fs::remove_dir(retained_dir.join(BLOCKER)).expect("unblock");
    assert!(retained_dir.join("Room%2Fa.json").is_file());
    assert!(staging.join("zzz.json").is_file());
    let before = single(&backend).await;
    set_mode(&retained_dir, 0o555);
    let removed = backend.remove_retained_message("Room/a").await;
    let after = single(&backend).await;
    let all_after = served(&backend).await;
    set_mode(&retained_dir, 0o755);
    backend.shutdown().await.expect("shutdown");
    assert_eq!(before, vec![("Room/a".to_string(), "staged".to_string())]);
    assert!(removed.is_err(), "remove reported {removed:?}");
    assert_eq!(after, before);
    assert_eq!(all_after, before);
}

#[cfg(unix)]
#[tokio::test]
async fn transient_unreadable_staging_entries_do_not_hide_waiting_copies_for_good() {
    let dir = tempfile::tempdir().expect("dir");
    let staging = dir.path().join("retained").join(".migrating");
    let backend = open_with_waiting_copy(dir.path(), "old").await;
    set_mode(&staging, 0o444);
    let during = backend.get_retained_message("Room/a").await;
    set_mode(&staging, 0o755);
    let after_restore = single(&backend).await;
    backend
        .store_retained_message("Room/a", retained("Room/a", "new", 0))
        .await
        .expect("store");
    backend
        .remove_retained_message("Room/a")
        .await
        .expect("remove");
    let after_remove = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let backend = FileBackend::new(dir.path()).await.expect("reopen");
    let restarted = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert!(during.is_ok(), "get reported {during:?}");
    assert_eq!(
        after_restore,
        vec![("Room/a".to_string(), "old".to_string())]
    );
    assert_eq!(after_remove, Vec::new());
    assert_eq!(restarted, Vec::new());
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_newer_current_survives_expiry_of_older_waiting_copy() {
    let dir = tempfile::tempdir().expect("dir");
    let backend = open_blocked(
        dir.path(),
        &[("Room%2Fa.json", expiring("Room/a", "old", 60, 1))],
    )
    .await;
    let current = dir.path().join("retained").join(BLOCKER);
    std::fs::remove_dir(&current).expect("unblock");
    write_json(&current, &retained("Room/a", "new", 0));
    set_mode(&current, 0o000);
    let during = backend.get_retained_message("Room/a").await;
    backend.cleanup_expired().await.expect("cleanup");
    let still_there = current.is_file();
    if still_there {
        set_mode(&current, 0o644);
    }
    let after = single(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert!(
        during.as_ref().is_err() || during.as_ref().is_ok_and(Option::is_none),
        "get served {during:?}"
    );
    assert!(
        still_there,
        "newer current file was deleted while unreadable"
    );
    assert_eq!(after, vec![("Room/a".to_string(), "new".to_string())]);
}

#[cfg(unix)]
#[tokio::test]
async fn remove_with_unreadable_waiting_copy_never_lets_it_return() {
    let dir = tempfile::tempdir().expect("dir");
    let staging = dir.path().join("retained").join(".migrating");
    let waiting = staging.join("Room%2Fa.json");
    let backend = open_with_waiting_copy(dir.path(), "old").await;
    set_mode(&staging, 0o555);
    backend
        .store_retained_message("Room/a", retained("Room/a", "new", 0))
        .await
        .expect("store");
    set_mode(&staging, 0o755);
    let before = single(&backend).await;
    set_mode(&waiting, 0o000);
    let removed = backend.remove_retained_message("Room/a").await;
    set_mode(&waiting, 0o644);
    let after = single(&backend).await;
    let all_after = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(before, vec![("Room/a".to_string(), "new".to_string())]);
    let expected = match removed {
        Ok(()) => Vec::new(),
        Err(_) => before,
    };
    assert_eq!(after, expected);
    assert_eq!(all_after, expected);
}

#[tokio::test]
async fn expiry_sweep_removes_expired_newest_waiting_copy_and_older_current() {
    let dir = tempfile::tempdir().expect("dir");
    let backend = open_blocked(
        dir.path(),
        &[("Room%2Fa.json", expiring("Room/a", "newer", 30, 1))],
    )
    .await;
    let current = dir.path().join("retained").join(BLOCKER);
    let waiting = dir
        .path()
        .join("retained")
        .join(".migrating")
        .join("Room%2Fa.json");
    std::fs::remove_dir(&current).expect("unblock");
    write_json(&current, &retained("Room/a", "older", 60));
    backend.cleanup_expired().await.expect("cleanup");
    let current_left = current.is_file();
    let waiting_left = waiting.is_file();
    backend.shutdown().await.expect("shutdown");
    assert!(!waiting_left, "expired newest waiting copy kept");
    assert!(!current_left, "older current file of an expired topic kept");
}

#[tokio::test]
async fn expiry_sweep_removes_expired_file_whose_content_names_another_topic() {
    let dir = tempfile::tempdir().expect("dir");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let current = dir.path().join("retained").join(BLOCKER);
    write_json(&current, &expiring("Other/b", "mismatched", 30, 1));
    let before = served(&backend).await;
    backend.cleanup_expired().await.expect("cleanup");
    let left = current.is_file();
    backend.shutdown().await.expect("shutdown");
    assert_eq!(before, Vec::new());
    assert!(!left, "expired retained file kept by the sweep");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn get_racing_remove_never_returns_an_older_waiting_copy() {
    let dir = tempfile::tempdir().expect("dir");
    let backend = std::sync::Arc::new(open_with_waiting_copy(dir.path(), "old").await);
    let staging = dir.path().join("retained").join(".migrating");
    let waiting = staging.join("Room%2Fa.json");
    let current = dir.path().join("retained").join(BLOCKER);
    for i in 0..2000 {
        write_json(
            &staging.join(format!("t%2F{i}.json")),
            &retained(&format!("t/{i}"), "other", 60),
        );
    }
    let started = std::time::Instant::now();
    backend.get_retained_message("Room/a").await.expect("warm");
    let scan = started.elapsed();
    let mut stale = Vec::new();
    for step in 0..40u32 {
        write_json(&waiting, &retained("Room/a", "old", 60));
        write_json(&current, &retained("Room/a", "new", 0));
        let remover = std::sync::Arc::clone(&backend);
        let remove = tokio::spawn(async move { remover.remove_retained_message("Room/a").await });
        tokio::time::sleep(scan * step / 40).await;
        let got = single(&backend).await;
        remove.await.expect("join").expect("remove");
        if got == vec![("Room/a".to_string(), "old".to_string())] {
            stale.push(step);
        }
    }
    backend.shutdown().await.expect("shutdown");
    assert_eq!(
        stale,
        Vec::<u32>::new(),
        "get returned the older copy while racing remove"
    );
}

#[tokio::test]
async fn expiry_sweep_removes_expired_waiting_copy_named_like_another_topic() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.path().join(".storage_version"), "2").expect("version");
    write_json(
        &retained_dir.join("room.json"),
        &expiring("Room", "collided", 30, 1),
    );
    std::fs::create_dir(retained_dir.join("%52oom.json")).expect("blocker");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let waiting = retained_dir.join(".migrating").join("room.json");
    assert!(waiting.is_file());
    let before = served(&backend).await;
    backend.cleanup_expired().await.expect("cleanup");
    let left = waiting.is_file();
    backend.shutdown().await.expect("shutdown");
    assert_eq!(before, Vec::new());
    assert!(!left, "expired waiting copy kept by the sweep");
}

#[cfg(unix)]
#[tokio::test]
async fn filter_serves_no_waiting_copy_when_hashed_current_is_unreadable() {
    let dir = tempfile::tempdir().expect("dir");
    let long_topic = format!("long/{}", "x".repeat(250));
    let backend = open_with_waiting_copy(dir.path(), "room").await;
    backend
        .store_retained_message(&long_topic, retained(&long_topic, "new", 0))
        .await
        .expect("store");
    let retained_dir = dir.path().join("retained");
    write_json(
        &retained_dir.join(".migrating").join("old.json"),
        &retained(&long_topic, "old", 60),
    );
    let hashed = std::fs::read_dir(&retained_dir)
        .expect("list")
        .map(|entry| entry.expect("entry").path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('~'))
        })
        .expect("hashed file");
    let before = backend
        .get_retained_message(&long_topic)
        .await
        .expect("get")
        .map(|message| payload(&message));
    set_mode(&hashed, 0o000);
    let one = backend.get_retained_message(&long_topic).await;
    let all: Vec<String> = backend
        .get_retained_messages("long/#")
        .await
        .expect("read")
        .into_iter()
        .map(|(_, message)| payload(&message))
        .collect();
    set_mode(&hashed, 0o644);
    backend.shutdown().await.expect("shutdown");
    assert_eq!(before.as_deref(), Some("new"));
    assert!(one.is_err(), "get served {one:?}");
    assert_eq!(all, Vec::<String>::new(), "filter served an older copy");
}

#[cfg(unix)]
#[tokio::test]
async fn remove_with_unreadable_waiting_copy_named_in_another_case_never_lets_it_return() {
    let dir = tempfile::tempdir().expect("dir");
    let topic = "\u{e4}rger";
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.path().join(".storage_version"), "2").expect("version");
    write_json(
        &retained_dir.join("\u{c4}rger.json"),
        &retained(topic, "old", 60),
    );
    std::fs::create_dir(retained_dir.join("%C3%A4rger.json")).expect("blocker");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let staging = retained_dir.join(".migrating");
    let waiting = staging.join("\u{c4}rger.json");
    assert!(waiting.is_file());
    std::fs::remove_dir(retained_dir.join("%C3%A4rger.json")).expect("unblock");
    set_mode(&staging, 0o555);
    backend
        .store_retained_message(topic, retained(topic, "new", 0))
        .await
        .expect("store");
    set_mode(&staging, 0o755);
    set_mode(&waiting, 0o000);
    let removed = backend.remove_retained_message(topic).await;
    set_mode(&waiting, 0o644);
    let after = backend
        .get_retained_message(topic)
        .await
        .expect("get")
        .map(|message| payload(&message));
    backend.shutdown().await.expect("shutdown");
    let expected = match removed {
        Ok(()) => None,
        Err(_) => Some("new".to_string()),
    };
    assert_eq!(after, expected, "remove returned {removed:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_newer_waiting_copy_does_not_let_older_current_be_served() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    let backend = open_blocked(
        dir.path(),
        &[("Room%2Fa.json", retained("Room/a", "newer", 0))],
    )
    .await;
    let waiting = retained_dir.join(".migrating").join("Room%2Fa.json");
    std::fs::remove_dir(retained_dir.join(BLOCKER)).expect("unblock");
    write_json(
        &retained_dir.join(BLOCKER),
        &retained("Room/a", "older", 60),
    );
    let before = single(&backend).await;
    set_mode(&waiting, 0o000);
    let during = backend
        .get_retained_message("Room/a")
        .await
        .map(|message| message.map(|message| payload(&message)));
    let all_during = served(&backend).await;
    set_mode(&waiting, 0o644);
    backend.shutdown().await.expect("shutdown");
    assert_eq!(before, vec![("Room/a".to_string(), "newer".to_string())]);
    assert!(
        during.as_ref().is_err() || during.as_ref().is_ok_and(Option::is_none),
        "get served {during:?}"
    );
    assert_eq!(
        all_during,
        Vec::new(),
        "filter served the older current file"
    );
}

#[tokio::test]
async fn remove_of_topic_whose_v3_path_is_a_directory_succeeds_and_keeps_it() {
    let dir = tempfile::tempdir().expect("dir");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let blocker = dir.path().join("retained").join(BLOCKER);
    std::fs::create_dir(&blocker).expect("blocker");
    let before = backend.get_retained_message("Room/a").await;
    let removed = backend.remove_retained_message("Room/a").await;
    let still_dir = blocker.is_dir();
    backend.shutdown().await.expect("shutdown");
    assert!(before.is_ok_and(|message| message.is_none()));
    assert!(removed.is_ok(), "remove reported {removed:?}");
    assert!(still_dir);
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_newer_legacy_named_waiting_copy_does_not_let_older_current_be_served() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    let backend = open_blocked(dir.path(), &[(LEGACY_NAME, retained("Room/a", "newer", 0))]).await;
    let waiting = retained_dir.join(".migrating").join(LEGACY_NAME);
    std::fs::remove_dir(retained_dir.join(BLOCKER)).expect("unblock");
    write_json(
        &retained_dir.join(BLOCKER),
        &retained("Room/a", "older", 60),
    );
    let before = single(&backend).await;
    set_mode(&waiting, 0o000);
    let during = backend
        .get_retained_message("Room/a")
        .await
        .map(|message| message.map(|message| payload(&message)));
    let all_during = served(&backend).await;
    set_mode(&waiting, 0o644);
    backend.shutdown().await.expect("shutdown");
    assert_eq!(before, vec![("Room/a".to_string(), "newer".to_string())]);
    assert!(
        during.as_ref().is_err() || during.as_ref().is_ok_and(Option::is_none),
        "get served {during:?}"
    );
    assert_eq!(
        all_during,
        Vec::new(),
        "filter served the older current file"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn remove_with_unreadable_legacy_named_waiting_copy_never_lets_it_return() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    let staging = retained_dir.join(".migrating");
    let backend = open_blocked(dir.path(), &[(LEGACY_NAME, retained("Room/a", "old", 60))]).await;
    let waiting = staging.join(LEGACY_NAME);
    std::fs::remove_dir(retained_dir.join(BLOCKER)).expect("unblock");
    set_mode(&staging, 0o555);
    backend
        .store_retained_message("Room/a", retained("Room/a", "new", 0))
        .await
        .expect("store");
    set_mode(&staging, 0o755);
    set_mode(&waiting, 0o000);
    let removed = backend.remove_retained_message("Room/a").await;
    set_mode(&waiting, 0o644);
    let after = backend
        .get_retained_message("Room/a")
        .await
        .expect("get")
        .map(|message| payload(&message));
    backend.shutdown().await.expect("shutdown");
    let expected = match removed {
        Ok(()) => None,
        Err(_) => Some("new".to_string()),
    };
    assert_eq!(after, expected, "remove returned {removed:?}");
}

#[cfg(unix)]
fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    names.sort();
    names
}

#[cfg(unix)]
#[tokio::test]
async fn restart_with_unreadable_hashed_current_never_serves_older_copy() {
    let dir = tempfile::tempdir().expect("dir");
    let long_topic = format!("long/{}", "x".repeat(195));
    let retained_dir = dir.path().join("retained");
    let backend = open_blocked(
        dir.path(),
        &[("Room%2Fa.json", retained("Room/a", "room", 60))],
    )
    .await;
    backend
        .store_retained_message(&long_topic, retained(&long_topic, "new", 0))
        .await
        .expect("store");
    write_json(
        &retained_dir.join(".migrating").join("old.json"),
        &retained(&long_topic, "old", 60),
    );
    let before = backend
        .get_retained_message(&long_topic)
        .await
        .expect("get")
        .map(|message| payload(&message));
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let hashed = std::fs::read_dir(&retained_dir)
        .expect("list")
        .map(|entry| entry.expect("entry").path())
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('~'))
        })
        .expect("hashed file");
    set_mode(&hashed, 0o000);
    let backend = FileBackend::new(dir.path()).await.expect("reopen");
    let root_after = files_in(&retained_dir);
    let staging_after = files_in(&retained_dir.join(".migrating"));
    let during = backend
        .get_retained_message(&long_topic)
        .await
        .map(|message| message.map(|message| payload(&message)));
    for name in &root_after {
        let path = retained_dir.join(name);
        if path.is_file() {
            set_mode(&path, 0o644);
        }
    }
    for name in &staging_after {
        set_mode(&retained_dir.join(".migrating").join(name), 0o644);
    }
    let after = backend
        .get_retained_message(&long_topic)
        .await
        .map(|message| message.map(|message| payload(&message)));
    let all = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let restarted = FileBackend::new(dir.path()).await.expect("reopen readable");
    let after_restart = restarted
        .get_retained_message(&long_topic)
        .await
        .expect("get after restart")
        .map(|message| payload(&message));
    restarted.shutdown().await.expect("shutdown");
    let staging_after_restart = files_in(&retained_dir.join(".migrating"));
    assert_eq!(before.as_deref(), Some("new"));
    assert!(
        !staging_after_restart.contains(&"old.json".to_string()),
        "{staging_after_restart:?}"
    );
    assert_eq!(after_restart.as_deref(), Some("new"));
    assert!(
        during.as_ref().is_err() || during.as_ref().is_ok_and(|m| m.as_deref() == Some("new")),
        "get served {during:?} while the newer hashed file was unreadable, root {root_after:?}"
    );
    assert_eq!(after.ok().flatten().as_deref(), Some("new"));
    assert_eq!(
        all.iter()
            .filter(|(topic, _)| topic.starts_with('~'))
            .collect::<Vec<_>>(),
        Vec::<&(String, String)>::new()
    );
}
