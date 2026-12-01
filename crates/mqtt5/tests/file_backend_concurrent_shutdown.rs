#![cfg(feature = "broker")]

use mqtt5::broker::storage::{FileBackend, QueuedMessage, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const MESSAGES: usize = 3000;

fn files(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("queues").join("sub")).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count()
    })
}

async fn loaded_backend(dir: &Path) -> Arc<FileBackend> {
    let backend = FileBackend::new(dir).await.expect("backend");
    let queue = backend.queue_handle("sub");
    for id in 0..MESSAGES {
        let mut payload = format!("{id:06}").into_bytes();
        payload.resize(16 * 1024, b'p');
        queue.push(QueuedMessage::new(
            PublishPacket::new("at", payload, QoS::AtLeastOnce),
            "sub".to_string(),
            QoS::AtLeastOnce,
            None,
        ));
    }
    drop(queue);
    Arc::new(backend)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_shutdown_returns_only_after_the_final_write() {
    let dir = tempfile::tempdir().expect("tempdir");
    let backend = loaded_backend(dir.path()).await;
    let first = {
        let backend = Arc::clone(&backend);
        tokio::spawn(async move { backend.shutdown().await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    let mut early = Vec::new();
    for _ in 0..200 {
        tokio::time::timeout(Duration::from_secs(60), backend.shutdown())
            .await
            .expect("second shutdown returns")
            .expect("shutdown");
        let on_disk = files(dir.path());
        let first_done = first.is_finished();
        if !first_done && on_disk < MESSAGES {
            early.push(on_disk);
        }
        if first_done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::timeout(Duration::from_secs(60), first)
        .await
        .expect("first shutdown returns")
        .expect("first")
        .expect("shutdown");
    assert!(
        early.is_empty(),
        "second shutdown() returned before the final write finished, files on disk at those returns: {early:?}"
    );
}
