#![cfg(feature = "broker")]

use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{FileBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::path::Path;

fn retained(topic: &str) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, topic.as_bytes().to_vec(), QoS::AtLeastOnce);
    packet.retain = true;
    RetainedMessage::new(packet)
}

async fn stored(dir: &Path) -> Vec<(String, String)> {
    let backend = FileBackend::new(dir).await.expect("open");
    let mut found: Vec<(String, String)> = backend
        .get_all_retained_messages()
        .await
        .expect("read")
        .into_iter()
        .map(|(topic, message)| {
            let payload = String::from_utf8_lossy(&message.to_publish_packet().payload).to_string();
            (topic, payload)
        })
        .collect();
    backend.shutdown().await.expect("shutdown");
    found.sort();
    found
}

async fn store(dir: &Path, topics: &[&str]) {
    let backend = FileBackend::new(dir).await.expect("open");
    for topic in topics {
        backend
            .store_retained_message(topic, retained(topic))
            .await
            .expect("store");
    }
    backend.shutdown().await.expect("shutdown");
}

fn pairs(topics: &[&str]) -> Vec<(String, String)> {
    let mut expected: Vec<(String, String)> = topics
        .iter()
        .map(|topic| ((*topic).to_string(), (*topic).to_string()))
        .collect();
    expected.sort();
    expected
}

fn write_legacy_directory(dir: &Path, version: &str, files: &[(&str, &str)]) {
    let retained_dir = dir.join("retained");
    std::fs::create_dir_all(&retained_dir).expect("retained dir");
    std::fs::write(dir.join(".storage_version"), version).expect("version");
    for (filename, topic) in files {
        std::fs::write(
            retained_dir.join(filename),
            serde_json::to_vec(&retained(topic)).expect("json"),
        )
        .expect("write retained file");
    }
}

#[tokio::test]
async fn topics_differing_only_in_case_keep_their_own_retained_message() {
    let dir = tempfile::tempdir().expect("dir");
    store(dir.path(), &["Room/a", "room/a"]).await;
    let found = stored(dir.path()).await;
    eprintln!("case pair: {found:?}");
    assert_eq!(found, pairs(&["Room/a", "room/a"]));
}

#[tokio::test]
async fn topics_differing_only_in_non_ascii_case_keep_their_own_retained_message() {
    let dir = tempfile::tempdir().expect("dir");
    store(
        dir.path(),
        &["Ärger/x", "ärger/x", "caf\u{e9}", "cafe\u{301}"],
    )
    .await;
    let found = stored(dir.path()).await;
    eprintln!("non-ascii pairs: {found:?}");
    assert_eq!(
        found,
        pairs(&["Ärger/x", "ärger/x", "caf\u{e9}", "cafe\u{301}"])
    );
}

#[tokio::test]
async fn control_distinct_topics_keep_their_own_retained_message() {
    let dir = tempfile::tempdir().expect("dir");
    store(dir.path(), &["Room/a", "hall/a"]).await;
    let found = stored(dir.path()).await;
    eprintln!("control pair: {found:?}");
    assert_eq!(found, pairs(&["Room/a", "hall/a"]));
}

#[tokio::test]
async fn retained_files_named_by_earlier_versions_load_under_their_topic() {
    let topics = ["Room/a", "$SYS/Up", "a%b c?d", "Ärger/ü x"];
    for version in ["1", "2"] {
        let dir = tempfile::tempdir().expect("dir");
        write_legacy_directory(
            dir.path(),
            version,
            &[
                ("Room%2Fa.json", "Room/a"),
                ("%24SYS%2FUp.json", "$SYS/Up"),
                ("a%25b c%3Fd.json", "a%b c?d"),
                ("Ärger%2Fü x.json", "Ärger/ü x"),
            ],
        );
        let found = stored(dir.path()).await;
        eprintln!("version {version} files: {found:?}");
        assert_eq!(found, pairs(&topics), "version {version}");

        store(dir.path(), &["room/a"]).await;
        let found = stored(dir.path()).await;
        let mut expected = topics.to_vec();
        expected.push("room/a");
        assert_eq!(found, pairs(&expected), "version {version}");
    }
}

#[tokio::test]
async fn malformed_retained_file_names_are_skipped_without_failing_startup() {
    let malformed = [
        ("bad%zz.json", "bad/zz"),
        ("trunc%4.json", "trunc/4"),
        ("plus%+F.json", "plus/f"),
        ("%FF%FE.json", "invalid/utf8"),
        ("wild%2B.json", "wild/plus"),
        ("nul%00.json", "nul/zero"),
    ];
    for version in ["2", "3"] {
        let dir = tempfile::tempdir().expect("dir");
        let mut files = malformed.to_vec();
        files.push(("good%2Ftopic.json", "good/topic"));
        write_legacy_directory(dir.path(), version, &files);
        let found = stored(dir.path()).await;
        eprintln!("version {version} with malformed names: {found:?}");
        assert_eq!(found, pairs(&["good/topic"]), "version {version}");
    }
}

#[tokio::test]
async fn long_topics_keep_their_retained_message() {
    let dir = tempfile::tempdir().expect("dir");
    let upper = "A".repeat(100);
    let longest_on_case_sensitive_names = "B".repeat(240);
    let beyond_name_limit = "c/".repeat(500);
    let non_ascii = "Ü".repeat(300);
    let topics = [
        upper.as_str(),
        longest_on_case_sensitive_names.as_str(),
        beyond_name_limit.as_str(),
        non_ascii.as_str(),
    ];
    store(dir.path(), &topics).await;
    let found = stored(dir.path()).await;
    assert_eq!(found, pairs(&topics));
}

#[tokio::test]
async fn legacy_long_name_migrates_to_a_hashed_name() {
    let dir = tempfile::tempdir().expect("dir");
    let long = "D".repeat(230);
    let legacy_name = format!("{long}.json");
    write_legacy_directory(dir.path(), "2", &[(legacy_name.as_str(), long.as_str())]);
    assert_eq!(stored(dir.path()).await, pairs(&[long.as_str()]));
    let names: Vec<String> = std::fs::read_dir(dir.path().join("retained"))
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .to_string()
        })
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].starts_with('~'), "{names:?}");
    assert_eq!(stored(dir.path()).await, pairs(&[long.as_str()]));
}

#[tokio::test]
async fn hashed_name_that_is_not_the_hash_of_its_topic_is_skipped() {
    let dir = tempfile::tempdir().expect("dir");
    let forged_name = format!("~{}.json", "0".repeat(64));
    write_legacy_directory(
        dir.path(),
        "3",
        &[
            (forged_name.as_str(), "x/y"),
            ("good%2Ftopic.json", "good/topic"),
        ],
    );
    assert_eq!(stored(dir.path()).await, pairs(&["good/topic"]));
}
