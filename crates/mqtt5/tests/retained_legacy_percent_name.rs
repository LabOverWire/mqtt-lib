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
