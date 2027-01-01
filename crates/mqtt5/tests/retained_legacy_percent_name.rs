#![cfg(feature = "broker")]

use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{FileBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn retained(topic: &str, payload: &str) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, payload.as_bytes().to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    RetainedMessage::new(packet)
}

fn write_legacy(dir: &Path, files: &[(&str, &str, &str)]) -> PathBuf {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.join(".storage_version"), "1").expect("version");
    for (filename, topic, payload) in files {
        let message = retained(topic, payload);
        std::fs::write(
            retained_dir.join(filename),
            serde_json::to_vec(&message).expect("json"),
        )
        .expect("write");
    }
    retained_dir
}

async fn served(backend: &FileBackend) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = backend
        .get_retained_messages("#")
        .await
        .expect("read")
        .into_iter()
        .map(|(topic, message)| (topic, String::from_utf8_lossy(&message.payload).to_string()))
        .collect();
    out.sort();
    out
}

async fn single(backend: &FileBackend, topic: &str) -> Option<String> {
    backend
        .get_retained_message(topic)
        .await
        .expect("get")
        .map(|message| String::from_utf8_lossy(&message.payload).to_string())
}

fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    out.sort();
    out
}

fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(topic, payload)| ((*topic).to_string(), (*payload).to_string()))
        .collect()
}

const LEGACY_FILES: [(&str, &str, &str); 4] = [
    ("sale_slash_50%off.json", "sale/50%off", "deal"),
    ("rate_slash_100%.json", "rate/100%", "full"),
    ("x%2_slash_y.json", "x%2/y", "short"),
    ("plain_slash_50off.json", "plain/50off", "control"),
];

const SERVED: [(&str, &str); 4] = [
    ("plain/50off", "control"),
    ("rate/100%", "full"),
    ("sale/50%off", "deal"),
    ("x%2/y", "short"),
];

#[tokio::test]
async fn legacy_name_without_percent_is_renamed_and_served() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(dir.path(), &[LEGACY_FILES[3]]);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let all = served(&backend).await;
    let one = single(&backend, "plain/50off").await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, pairs(&[SERVED[0]]));
    assert_eq!(one.as_deref(), Some("control"));
    assert_eq!(names(&retained_dir), vec!["plain%2F50off.json"]);
}

#[tokio::test]
async fn legacy_names_with_raw_percent_are_renamed_and_served() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(dir.path(), &LEGACY_FILES);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let all = served(&backend).await;
    let one = single(&backend, "sale/50%off").await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, pairs(&SERVED));
    assert_eq!(one.as_deref(), Some("deal"));
    assert_eq!(
        names(&retained_dir),
        vec![
            "plain%2F50off.json",
            "rate%2F100%25.json",
            "sale%2F50%25off.json",
            "x%252%2Fy.json",
        ]
    );
}

#[tokio::test]
async fn waiting_legacy_copy_with_raw_percent_is_served_and_removable() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(dir.path(), &[LEGACY_FILES[0]]);
    std::fs::create_dir(retained_dir.join("sale%2F50%25off.json")).expect("blocker");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    assert!(retained_dir
        .join(".migrating")
        .join("sale_slash_50%off.json")
        .is_file());
    let all = served(&backend).await;
    backend
        .remove_retained_message("sale/50%off")
        .await
        .expect("remove");
    let after_remove = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, pairs(&[SERVED[2]]));
    assert!(
        after_remove.is_empty(),
        "removed topic still served: {after_remove:?}"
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

#[cfg(unix)]
#[tokio::test]
async fn unrenamed_legacy_names_with_raw_percent_are_served_then_migrated() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(dir.path(), &LEGACY_FILES[..3]);
    let readonly = Mode::set(&retained_dir, 0o555, 0o755);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let while_blocked = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    drop(readonly);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let after_retry = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(while_blocked, pairs(&SERVED[1..]));
    assert_eq!(after_retry, pairs(&SERVED[1..]));
    assert_eq!(
        names(&retained_dir),
        vec![
            "rate%2F100%25.json",
            "sale%2F50%25off.json",
            "x%252%2Fy.json"
        ]
    );
}

#[tokio::test]
async fn undecodable_name_that_is_not_the_old_name_of_its_topic_is_skipped() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(
        dir.path(),
        &[
            ("junk_slash_50%off.json", "other/50%off", "stray"),
            ("bad%zz.json", "bad/zz", "stray"),
            LEGACY_FILES[0],
        ],
    );
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let all = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, pairs(&[SERVED[2]]));
    assert_eq!(
        names(&retained_dir),
        vec![
            "bad%zz.json",
            "junk_slash_50%off.json",
            "sale%2F50%25off.json"
        ]
    );
}

#[tokio::test]
async fn legacy_percent_name_in_another_letter_case_is_served_under_its_topic() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(
        dir.path(),
        &[("Sale_slash_50%off.json", "sale/50%off", "deal")],
    );
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let all = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, pairs(&[SERVED[2]]));
    assert_eq!(names(&retained_dir), vec!["sale%2F50%25off.json"]);
}

#[tokio::test]
async fn store_opened_by_a_version_3_release_serves_its_legacy_percent_files() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(
        dir.path(),
        &[
            LEGACY_FILES[0],
            LEGACY_FILES[1],
            ("plain%2F50off.json", "plain/50off", "control"),
        ],
    );
    std::fs::write(dir.path().join(".storage_version"), "3").expect("version");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let all = served(&backend).await;
    let one = single(&backend, "sale/50%off").await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, pairs(&SERVED[..3]));
    assert_eq!(one.as_deref(), Some("deal"));
    assert_eq!(
        names(&retained_dir),
        vec![
            "plain%2F50off.json",
            "rate%2F100%25.json",
            "sale%2F50%25off.json"
        ]
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".storage_version")).expect("version"),
        "3"
    );
}

#[tokio::test]
async fn store_opened_by_a_version_3_release_keeps_names_that_decode() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(dir.path(), &[LEGACY_FILES[3]]);
    std::fs::write(dir.path().join(".storage_version"), "3\n").expect("version");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    backend.shutdown().await.expect("shutdown");
    assert_eq!(names(&retained_dir), vec!["plain_slash_50off.json"]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".storage_version")).expect("version"),
        "3\n"
    );
}

#[tokio::test]
async fn store_opened_by_a_version_3_release_with_nothing_to_rename_keeps_its_version_file() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(
        dir.path(),
        &[("plain%2F50off.json", "plain/50off", "control")],
    );
    std::fs::write(dir.path().join(".storage_version"), "3\n").expect("version");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let all = served(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(all, pairs(&[SERVED[0]]));
    assert_eq!(names(&retained_dir), vec!["plain%2F50off.json"]);
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".storage_version")).expect("version"),
        "3\n"
    );
}

#[tokio::test]
async fn cleanup_leaves_a_corrupt_undecodable_name_alone_after_a_complete_migration() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = write_legacy(dir.path(), &[]);
    std::fs::write(dir.path().join(".storage_version"), "3").expect("version");
    std::fs::write(retained_dir.join("bad%zz.json"), b"not json").expect("write");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    backend.cleanup_expired().await.expect("cleanup");
    backend.shutdown().await.expect("shutdown");
    assert_eq!(names(&retained_dir), vec!["bad%zz.json"]);
}

#[cfg(unix)]
async fn outcomes_with_unreadable_waiting_copy(
    legacy_name: &str,
    topic: &str,
    current_name: &str,
) -> (bool, bool, bool, Vec<(String, String)>) {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.path().join(".storage_version"), "1").expect("version");
    let mut old = retained(topic, "old");
    old.stored_at_secs -= 60;
    std::fs::write(
        retained_dir.join(legacy_name),
        serde_json::to_vec(&old).expect("json"),
    )
    .expect("write");
    std::fs::create_dir(retained_dir.join(current_name)).expect("blocker");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    std::fs::remove_dir(retained_dir.join(current_name)).expect("unblock");
    std::fs::write(
        retained_dir.join(current_name),
        serde_json::to_vec(&retained(topic, "current")).expect("json"),
    )
    .expect("write current");
    let waiting = retained_dir.join(".migrating").join(legacy_name);
    let unreadable = Mode::set(&waiting, 0o000, 0o644);
    let get_failed = backend.get_retained_message(topic).await.is_err();
    let filtered = served(&backend).await;
    let store_failed = backend
        .store_retained_message(topic, retained(topic, "new"))
        .await
        .is_err();
    let remove_failed = backend.remove_retained_message(topic).await.is_err();
    drop(unreadable);
    backend.shutdown().await.expect("shutdown");
    (get_failed, store_failed, remove_failed, filtered)
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_waiting_legacy_copy_without_percent_blocks_its_topic() {
    let outcome = outcomes_with_unreadable_waiting_copy(
        "plain_slash_50off.json",
        "plain/50off",
        "plain%2F50off.json",
    )
    .await;
    assert_eq!(outcome, (true, true, true, Vec::new()));
}

#[cfg(unix)]
#[tokio::test]
async fn unreadable_waiting_legacy_copy_with_percent_blocks_its_topic() {
    let outcome = outcomes_with_unreadable_waiting_copy(
        "sale_slash_50%off.json",
        "sale/50%off",
        "sale%2F50%25off.json",
    )
    .await;
    assert_eq!(outcome, (true, true, true, Vec::new()));
}
