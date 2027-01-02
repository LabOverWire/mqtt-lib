#![cfg(all(feature = "broker", unix))]

use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{FileBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn retained(topic: &str, payload: &str, age_secs: u64) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, payload.as_bytes().to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    let mut message = RetainedMessage::new(packet);
    message.stored_at_secs -= age_secs;
    message
}

fn write_json(path: &Path, message: &RetainedMessage) {
    std::fs::write(path, serde_json::to_vec(message).expect("json")).expect("write");
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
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

#[tokio::test]
async fn lowercase_legacy_root_file_that_kept_its_name_is_served_for_its_topic() {
    let mut observed = Vec::new();
    for name in ["room_slash_a", "Room_slash_a"] {
        let topic = name.replace("_slash_", "/");
        let dir = tempfile::tempdir().expect("dir");
        let retained_dir = dir.path().join("retained");
        std::fs::create_dir_all(&retained_dir).expect("retained dir");
        std::fs::write(dir.path().join(".storage_version"), "2").expect("version");
        write_json(
            &retained_dir.join(format!("{name}.json")),
            &retained(&topic, "legacy", 0),
        );
        set_mode(&retained_dir, 0o555);
        let backend = FileBackend::new(dir.path()).await;
        set_mode(&retained_dir, 0o755);
        let backend = backend.expect("open");
        assert!(retained_dir.join(format!("{name}.json")).is_file());
        let all = served(&backend).await;
        let one = backend
            .get_retained_message(&topic)
            .await
            .expect("get")
            .map(|m| String::from_utf8_lossy(&m.payload).to_string());
        backend.shutdown().await.expect("shutdown");
        observed.push((name, all, one));
    }
    for (name, all, one) in &observed {
        let topic = name.replace("_slash_", "/");
        assert_eq!(
            all,
            &vec![(topic.clone(), "legacy".to_string())],
            "{name}: filter={all:?}"
        );
        assert_eq!(
            one.as_deref(),
            Some("legacy"),
            "{name}: get({topic})={one:?}"
        );
    }
}

#[tokio::test]
async fn removed_topic_does_not_come_back_from_lowercase_legacy_file_unreadable_at_start() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.path().join(".storage_version"), "2").expect("version");
    let legacy = retained_dir.join("room_slash_a.json");
    write_json(&legacy, &retained("room/a", "legacy", 120));
    write_json(
        &retained_dir.join("room%2Fa.json"),
        &retained("room/a", "current", 0),
    );
    set_mode(&legacy, 0o000);
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let removed = backend.remove_retained_message("room/a").await;
    set_mode(&legacy, 0o644);
    let after = served(&backend).await;
    let one = backend
        .get_retained_message("room/a")
        .await
        .map(|m| m.map(|m| String::from_utf8_lossy(&m.payload).to_string()));
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let reopened = FileBackend::new(dir.path()).await.expect("reopen");
    let after_restart = served(&reopened).await;
    let one_restart = reopened
        .get_retained_message("room/a")
        .await
        .map(|m| m.map(|m| String::from_utf8_lossy(&m.payload).to_string()));
    reopened.shutdown().await.expect("shutdown");
    let legacy_back = after
        .iter()
        .chain(after_restart.iter())
        .any(|(_, p)| p == "legacy")
        || format!("{one:?}{one_restart:?}").contains("legacy");
    assert!(
        removed.is_err() || !legacy_back,
        "old message came back after Ok remove"
    );
}

async fn payload_of(backend: &FileBackend, topic: &str) -> Option<String> {
    backend
        .get_retained_message(topic)
        .await
        .expect("get")
        .map(|message| String::from_utf8_lossy(&message.payload).to_string())
}

#[tokio::test]
async fn topic_whose_name_holds_token_text_is_stored_and_removed_during_incomplete_migration() {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.path().join(".storage_version"), "2").expect("version");
    let literal = retained_dir.join("room_slash_a.json");
    write_json(&literal, &retained("room_slash_a", "v2", 60));
    write_json(
        &retained_dir.join("x_slash_y.json"),
        &retained("x/y", "xy", 60),
    );
    set_mode(&retained_dir, 0o555);
    let backend = FileBackend::new(dir.path()).await;
    set_mode(&retained_dir, 0o755);
    let backend = backend.expect("open");
    assert!(literal.is_file(), "staging should have failed");
    assert_eq!(
        served(&backend).await,
        vec![
            ("room_slash_a".to_string(), "v2".to_string()),
            ("x/y".to_string(), "xy".to_string())
        ]
    );
    assert_eq!(
        payload_of(&backend, "room_slash_a").await.as_deref(),
        Some("v2")
    );
    backend
        .store_retained_message("room_slash_a", retained("room_slash_a", "new", 0))
        .await
        .expect("store");
    assert!(literal.is_file(), "stored file deleted");
    assert_eq!(
        payload_of(&backend, "room_slash_a").await.as_deref(),
        Some("new")
    );
    backend
        .remove_retained_message("room_slash_a")
        .await
        .expect("remove");
    assert_eq!(payload_of(&backend, "room_slash_a").await, None);
    assert_eq!(
        served(&backend).await,
        vec![("x/y".to_string(), "xy".to_string())]
    );
    backend.shutdown().await.expect("shutdown");
    drop(backend);
    let reopened = FileBackend::new(dir.path()).await.expect("reopen");
    assert_eq!(payload_of(&reopened, "room_slash_a").await, None);
    assert_eq!(payload_of(&reopened, "x/y").await.as_deref(), Some("xy"));
    reopened.shutdown().await.expect("shutdown");
}
