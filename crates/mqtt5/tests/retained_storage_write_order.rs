#![cfg(feature = "broker")]
use mqtt5::broker::router::MessageRouter;
use mqtt5::broker::{DynamicStorage, FileBackend, StorageBackend};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::path::Path;
use std::sync::Arc;

const TOPICS: u32 = 40;
const WRITERS: u32 = 8;
const PUBLISHES_PER_WRITER: u32 = 10;

fn retained(topic: &str, payload: Vec<u8>) -> PublishPacket {
    let mut publish = PublishPacket::new(topic, payload, QoS::AtMostOnce);
    publish.retain = true;
    publish
}

fn store_payload(writer: u32, n: u32) -> Vec<u8> {
    format!("{writer}-{n}").into_bytes()
}

fn store_or_remove_payload(writer: u32, n: u32) -> Vec<u8> {
    if (writer + n).is_multiple_of(2) {
        Vec::new()
    } else {
        store_payload(writer, n)
    }
}

async fn open_router(dir: &Path) -> (Arc<MessageRouter>, Arc<DynamicStorage>) {
    let storage = Arc::new(DynamicStorage::File(FileBackend::new(dir).await.unwrap()));
    let router = Arc::new(MessageRouter::with_storage(Arc::clone(&storage)));
    router.initialize().await.unwrap();
    (router, storage)
}

async fn publish_concurrently(
    router: &Arc<MessageRouter>,
    topic: &str,
    payload: fn(u32, u32) -> Vec<u8>,
) {
    let tasks: Vec<_> = (0..WRITERS)
        .map(|writer| {
            let router = Arc::clone(router);
            let topic = topic.to_owned();
            tokio::spawn(async move {
                for n in 0..PUBLISHES_PER_WRITER {
                    router
                        .route_message(&retained(&topic, payload(writer, n)), None)
                        .await;
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
}

async fn memory_payload(router: &MessageRouter, topic: &str) -> Option<Vec<u8>> {
    router
        .get_retained_messages(topic)
        .await
        .first()
        .map(|publish| publish.payload.to_vec())
}

async fn stored_payload(storage: &DynamicStorage, topic: &str) -> Option<Vec<u8>> {
    storage
        .get_retained_message(topic)
        .await
        .unwrap()
        .map(|message| message.to_publish_packet().payload.to_vec())
}

async fn count_storage_mismatches(payload: fn(u32, u32) -> Vec<u8>) -> u32 {
    let dir = tempfile::tempdir().unwrap();
    let (router, storage) = open_router(dir.path()).await;
    let mut mismatches = 0;
    for round in 0..TOPICS {
        let topic = format!("race/{round}");
        publish_concurrently(&router, &topic, payload).await;
        if memory_payload(&router, &topic).await != stored_payload(&storage, &topic).await {
            mismatches += 1;
        }
    }
    mismatches
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn stored_retained_matches_memory_after_concurrent_publishes() {
    let mismatches = count_storage_mismatches(store_payload).await;
    assert_eq!(
        mismatches, 0,
        "topics where storage holds a different retained value than memory"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn stored_retained_matches_memory_after_concurrent_stores_and_removals() {
    let mismatches = count_storage_mismatches(store_or_remove_payload).await;
    assert_eq!(
        mismatches, 0,
        "topics where storage disagrees with memory after interleaved stores and removals"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn restarted_router_serves_last_retained_value_from_before_restart() {
    let dir = tempfile::tempdir().unwrap();
    let topics: Vec<String> = (0..TOPICS)
        .map(|round| format!("restart/{round}"))
        .collect();

    let (router, storage) = open_router(dir.path()).await;
    let mut before_restart = Vec::new();
    for topic in &topics {
        publish_concurrently(&router, topic, store_or_remove_payload).await;
        before_restart.push(memory_payload(&router, topic).await);
    }
    drop(router);
    storage.shutdown().await.unwrap();
    drop(storage);

    let (restarted, restarted_storage) = open_router(dir.path()).await;
    let mut mismatches = 0;
    for (topic, expected) in topics.iter().zip(&before_restart) {
        let served = memory_payload(&restarted, topic).await;
        if served != *expected || stored_payload(&restarted_storage, topic).await != *expected {
            mismatches += 1;
        }
    }
    assert_eq!(
        mismatches, 0,
        "topics whose retained value after restart differs from the value in memory before it"
    );
}
