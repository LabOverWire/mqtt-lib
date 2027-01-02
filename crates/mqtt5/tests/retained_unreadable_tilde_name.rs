#![cfg(all(feature = "broker", unix))]

use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{FileBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn log_of_start_with_unreadable(name: &str, captured: &Captured) -> String {
    captured
        .0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained");
    std::fs::write(dir.path().join(".storage_version"), "3").expect("version");
    let path = retained_dir.join(name);
    std::fs::write(&path, b"{}").expect("write");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    backend.shutdown().await.expect("shutdown");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    String::from_utf8_lossy(&captured.0.lock().unwrap_or_else(PoisonError::into_inner)).to_string()
}

#[tokio::test]
async fn unreadable_undecodable_tilde_name_leaves_a_migrated_directory_complete() {
    let captured = Captured::default();
    let writer = captured.clone();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish(),
    )
    .expect("subscriber");
    let control = log_of_start_with_unreadable("bad%zz.json", &captured).await;
    let tilde = log_of_start_with_unreadable("~bad%zz.json", &captured).await;
    assert!(!control.contains("kept their old names"), "{control}");
    assert!(!tilde.contains("kept their old names"), "{tilde}");
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

fn version_2_dir_with_tilde_topic(dir: &Path, topic: &str, unreadable: bool) -> PathBuf {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained");
    std::fs::write(dir.join(".storage_version"), "2").expect("version");
    let mut packet = PublishPacket::new(topic, b"v2".to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    let path = retained_dir.join(format!("{topic}.json"));
    std::fs::write(
        &path,
        serde_json::to_vec(&RetainedMessage::new(packet)).expect("json"),
    )
    .expect("write");
    if unreadable {
        set_mode(&path, 0o000);
    }
    path
}

async fn payload_of(backend: &FileBackend, topic: &str) -> Option<String> {
    backend
        .get_retained_message(topic)
        .await
        .expect("get")
        .map(|message| String::from_utf8_lossy(&message.payload).to_string())
}

async fn served_after_remove_and_restart(topic: &str, unreadable: bool) -> Option<String> {
    let dir = tempfile::tempdir().expect("dir");
    let path = version_2_dir_with_tilde_topic(dir.path(), topic, unreadable);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    backend
        .remove_retained_message(topic)
        .await
        .expect("remove");
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    if path.exists() {
        set_mode(&path, 0o644);
    }
    let backend = FileBackend::new(dir.path()).await.expect("reopen");
    let served = payload_of(&backend, topic).await;
    backend.shutdown().await.expect("shutdown");
    served
}

async fn served_once_readable(topic: &str, unreadable: bool) -> Option<String> {
    let dir = tempfile::tempdir().expect("dir");
    let path = version_2_dir_with_tilde_topic(dir.path(), topic, unreadable);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let retained_dir = dir.path().join("retained");
    for entry in std::fs::read_dir(&retained_dir).expect("list") {
        let file = entry.expect("entry").path();
        if file.is_file() {
            set_mode(&file, 0o644);
        }
    }
    let served = payload_of(&backend, topic).await;
    backend.shutdown().await.expect("shutdown");
    assert!(!path.exists() || !unreadable, "version 2 name kept");
    served
}

fn version_2_tilde_topics() -> [String; 2] {
    ["~foo".to_string(), format!("~{}", "ab".repeat(32))]
}

#[tokio::test]
async fn removed_version_2_tilde_topic_stays_removed_whether_or_not_readable_at_start() {
    for topic in version_2_tilde_topics() {
        assert_eq!(
            served_after_remove_and_restart(&topic, false).await,
            None,
            "{topic}"
        );
        assert_eq!(
            served_after_remove_and_restart(&topic, true).await,
            None,
            "{topic}"
        );
    }
}

#[tokio::test]
async fn version_2_tilde_topic_unreadable_at_start_is_served_once_readable() {
    for topic in version_2_tilde_topics() {
        assert_eq!(
            served_once_readable(&topic, false).await.as_deref(),
            Some("v2"),
            "{topic}"
        );
        assert_eq!(
            served_once_readable(&topic, true).await.as_deref(),
            Some("v2"),
            "{topic}"
        );
    }
}
