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

fn legacy_name(topic: &str) -> String {
    topic
        .replace('/', "_slash_")
        .replace('+', "_plus_")
        .replace('#', "_hash_")
        .replace('$', "_dollar_")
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

async fn served_while_newer_legacy_copy_is_unreadable(
    topic: &str,
    legacy_stem: &str,
    v3_stem: &str,
) -> (Vec<(String, String)>, String) {
    let dir = tempfile::tempdir().expect("dir");
    let retained_dir = dir.path().join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.path().join(".storage_version"), "2").expect("version");
    let legacy = format!("{legacy_stem}.json");
    write_json(&retained_dir.join(&legacy), &retained(topic, "newer", 0));
    let blocker = retained_dir.join(format!("{v3_stem}.json"));
    std::fs::create_dir(&blocker).expect("blocker");
    let backend = FileBackend::new(dir.path()).await.expect("open");
    let waiting = retained_dir.join(".migrating").join(&legacy);
    assert!(waiting.is_file(), "legacy copy not waiting");
    std::fs::remove_dir(&blocker).expect("unblock");
    write_json(&blocker, &retained(topic, "older", 60));
    set_mode(&waiting, 0o000);
    let during = served(&backend).await;
    let get = format!(
        "{:?}",
        backend
            .get_retained_message(topic)
            .await
            .map(|m| m.map(|m| String::from_utf8_lossy(&m.payload).to_string()))
    );
    set_mode(&waiting, 0o644);
    backend.shutdown().await.expect("shutdown");
    (during, get)
}

#[tokio::test]
async fn legacy_names_with_literal_tokens_or_percent_tie_to_their_topic() {
    let cases = [
        ("Room/a_plus_b", "%52oom%2Fa_plus_b"),
        ("Room/a_slash_b", "%52oom%2Fa_slash_b"),
        ("Room/a%41", "%52oom%2Fa%2541"),
        ("back_slash/x", "back_slash%2Fx"),
        ("Room/ab", "%52oom%2Fab"),
    ];
    let mut failures = Vec::new();
    for (topic, v3_stem) in cases {
        let (during, get) =
            served_while_newer_legacy_copy_is_unreadable(topic, &legacy_name(topic), v3_stem).await;
        if !during.is_empty() || !get.starts_with("Err(") {
            failures.push(format!("{topic}: filter={during:?} get={get}"));
        }
    }
    assert!(failures.is_empty(), "older copy served: {failures:#?}");
}

#[tokio::test]
async fn legacy_name_stored_in_another_case_ties_to_its_topic() {
    let (during, get) = served_while_newer_legacy_copy_is_unreadable(
        "Room/a_plus_b",
        "room_SLASH_a_plus_b",
        "%52oom%2Fa_plus_b",
    )
    .await;
    assert!(
        during.is_empty() && get.starts_with("Err("),
        "filter={during:?} get={get}"
    );
}

#[tokio::test]
async fn unreadable_copy_of_another_topic_does_not_hide_a_topic() {
    let (during, get) = served_while_newer_legacy_copy_is_unreadable(
        "Room/a_plus_b",
        "Room_slash_a_plus_c",
        "%52oom%2Fa_plus_b",
    )
    .await;
    assert_eq!(
        during,
        vec![("Room/a_plus_b".to_string(), "older".to_string())]
    );
    assert_eq!(get, "Ok(Some(\"older\"))");
}

#[tokio::test]
async fn legacy_name_with_non_ascii_level_in_another_form_ties_to_its_topic() {
    let cases = [
        (
            "Bäume/a_plus_b",
            "Ba\u{308}ume_slash_a_plus_b",
            "%42%C3%A4ume%2Fa_plus_b",
        ),
        (
            "Ärger/a_plus_b",
            "ärger_slash_a_plus_b",
            "%C3%84rger%2Fa_plus_b",
        ),
    ];
    let mut failures = Vec::new();
    for (topic, legacy_stem, v3_stem) in cases {
        let (during, get) =
            served_while_newer_legacy_copy_is_unreadable(topic, legacy_stem, v3_stem).await;
        if !during.is_empty() || !get.starts_with("Err(") {
            failures.push(format!("{topic}: filter={during:?} get={get}"));
        }
    }
    assert!(failures.is_empty(), "older copy served: {failures:#?}");
}

#[tokio::test]
async fn unreadable_copy_with_another_token_kind_does_not_hide_a_topic() {
    let cases = [
        ("Room_plus_b", "Room_slash_b", "%52oom_plus_b"),
        ("Room$b", "Room_slash_b", "%52oom%24b"),
        ("/sys/x", "_dollar_SYS_slash_x", "%2Fsys%2Fx"),
        ("a/b", "a_dollar_b", "a%2Fb"),
    ];
    let mut failures = Vec::new();
    for (topic, legacy_stem, v3_stem) in cases {
        let (during, get) =
            served_while_newer_legacy_copy_is_unreadable(topic, legacy_stem, v3_stem).await;
        if during != vec![(topic.to_string(), "older".to_string())] || get != "Ok(Some(\"older\"))"
        {
            failures.push(format!(
                "{topic} vs {legacy_stem}: filter={during:?} get={get}"
            ));
        }
    }
    assert!(failures.is_empty(), "topic hidden: {failures:#?}");
}
