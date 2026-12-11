#![cfg(feature = "broker")]

use mqtt5::broker::storage::RetainedMessage;
use mqtt5::broker::{FileBackend, Storage};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::future::Future;
use std::path::Path;
use std::pin::pin;
use std::task::{Context, Waker};
use std::time::Duration;

const TOPIC: &str = "cancel/topic";

fn retained_files(path: &Path) -> usize {
    std::fs::read_dir(path)
        .expect("read_dir")
        .map(|entry| entry.expect("entry").path())
        .map(|entry| {
            if entry.is_dir() {
                retained_files(&entry)
            } else {
                usize::from(
                    entry.extension().is_some_and(|ext| ext == "json")
                        && entry.to_string_lossy().contains("retained"),
                )
            }
        })
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_remove_retained_leaves_cache_and_backend_agreeing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let storage = Storage::new(FileBackend::new(dir.path()).await.expect("backend"));
    storage
        .store_retained(
            TOPIC,
            RetainedMessage::new(PublishPacket::new(TOPIC, &b"v"[..], QoS::AtMostOnce)),
        )
        .await
        .expect("store");
    assert_eq!(retained_files(dir.path()), 1, "retained file written");

    {
        let mut remove = pin!(storage.remove_retained(TOPIC));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            remove.as_mut().poll(&mut cx).is_pending(),
            "remove_retained completed on its first poll, so nothing was cancelled"
        );
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let cached = storage.get_retained_matching(TOPIC).await.len();
    let stored = retained_files(dir.path());
    assert_eq!(
        cached, stored,
        "after a cancelled remove_retained the cache holds {cached} and the backend holds {stored}"
    );
}
