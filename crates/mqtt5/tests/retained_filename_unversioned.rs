#![cfg(feature = "broker")]

use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{FileBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::path::Path;

fn retained(topic: &str, payload: &str) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, payload.as_bytes().to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    RetainedMessage::new(packet)
}

fn write_legacy(dir: &Path, version: Option<&str>) {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    if let Some(version) = version {
        std::fs::write(dir.join(".storage_version"), version).expect("version");
    }
    std::fs::write(
        retained_dir.join("Room%2Fa.json"),
        serde_json::to_vec(&retained("Room/a", "old")).expect("json"),
    )
    .expect("write");
}

async fn payloads_after_store_then_remove(version: Option<&str>) -> (Vec<String>, Vec<String>) {
    let dir = tempfile::tempdir().expect("dir");
    write_legacy(dir.path(), version);
    {
        let backend = FileBackend::new(dir.path()).await.expect("open");
        backend
            .store_retained_message("Room/a", retained("Room/a", "new"))
            .await
            .expect("store");
        backend.shutdown().await.expect("shutdown");
    }
    let after_store = {
        let backend = FileBackend::new(dir.path()).await.expect("reopen");
        let found: Vec<String> = backend
            .get_all_retained_messages()
            .await
            .expect("read")
            .into_iter()
            .map(|(topic, m)| format!("{topic}={}", String::from_utf8_lossy(&m.payload)))
            .collect();
        backend
            .remove_retained_message("Room/a")
            .await
            .expect("remove");
        backend.shutdown().await.expect("shutdown");
        found
    };
    let backend = FileBackend::new(dir.path()).await.expect("reopen");
    let after_remove: Vec<String> = backend
        .get_all_retained_messages()
        .await
        .expect("read")
        .into_iter()
        .map(|(topic, m)| format!("{topic}={}", String::from_utf8_lossy(&m.payload)))
        .collect();
    backend.shutdown().await.expect("shutdown");
    let names: Vec<String> = std::fs::read_dir(dir.path().join("retained"))
        .expect("ls")
        .map(|e| e.expect("e").file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        names.len(),
        usize::from(!after_remove.is_empty()),
        "files left: {names:?}"
    );
    (after_store, after_remove)
}

#[tokio::test]
async fn control_versioned_legacy_dir_store_and_remove() {
    let (after_store, after_remove) = payloads_after_store_then_remove(Some("2")).await;
    assert_eq!(after_store, vec!["Room/a=new".to_string()]);
    assert!(after_remove.is_empty());
}

#[tokio::test]
async fn unversioned_legacy_dir_is_migrated_before_store_and_remove() {
    let (after_store, after_remove) = payloads_after_store_then_remove(None).await;
    assert_eq!(after_store, vec!["Room/a=new".to_string()]);
    assert!(
        after_remove.is_empty(),
        "removed retained message came back: {after_remove:?}"
    );
}
