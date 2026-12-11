#![cfg(feature = "broker")]
use mqtt5::broker::storage::{ClientSession, QueueHandle, QueuedMessage, RetainedMessage};
use mqtt5::broker::{MemoryBackend, Storage, StorageBackend};
use mqtt5::error::Result;
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

const TOPIC: &str = "race/topic";

struct PausingLoad {
    inner: Arc<MemoryBackend>,
    snapshot_taken: Arc<Notify>,
    resume: Arc<Notify>,
}

impl StorageBackend for PausingLoad {
    fn queue_handle(&self, client_id: &str) -> QueueHandle {
        self.inner.queue_handle(client_id)
    }
    async fn store_retained_message(&self, topic: &str, message: RetainedMessage) -> Result<()> {
        self.inner.store_retained_message(topic, message).await
    }
    async fn get_retained_message(&self, topic: &str) -> Result<Option<RetainedMessage>> {
        self.inner.get_retained_message(topic).await
    }
    async fn remove_retained_message(&self, topic: &str) -> Result<()> {
        self.inner.remove_retained_message(topic).await
    }
    async fn remove_expired_retained_message(&self, topic: &str) -> Result<()> {
        self.inner.remove_expired_retained_message(topic).await
    }
    async fn get_retained_messages(&self, f: &str) -> Result<Vec<(String, RetainedMessage)>> {
        self.inner.get_retained_messages(f).await
    }
    async fn get_all_retained_messages(&self) -> Result<Vec<(String, RetainedMessage)>> {
        let snapshot = self.inner.get_all_retained_messages().await?;
        self.snapshot_taken.notify_one();
        self.resume.notified().await;
        Ok(snapshot)
    }
    async fn store_session(&self, session: ClientSession) -> Result<()> {
        self.inner.store_session(session).await
    }
    async fn get_session(&self, client_id: &str) -> Result<Option<ClientSession>> {
        self.inner.get_session(client_id).await
    }
    async fn remove_session(&self, client_id: &str) -> Result<()> {
        self.inner.remove_session(client_id).await
    }
    async fn queue_message(&self, message: QueuedMessage) -> Result<()> {
        self.inner.queue_message(message).await
    }
    async fn get_queued_messages(&self, client_id: &str) -> Result<Vec<QueuedMessage>> {
        self.inner.get_queued_messages(client_id).await
    }
    async fn remove_queued_messages(&self, client_id: &str) -> Result<()> {
        self.inner.remove_queued_messages(client_id).await
    }
    async fn cleanup_expired(&self) -> Result<()> {
        self.inner.cleanup_expired().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initialize_does_not_resurrect_concurrently_removed_message() {
    let inner = Arc::new(MemoryBackend::new());
    let snapshot_taken = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let storage = Arc::new(Storage::new(PausingLoad {
        inner: Arc::clone(&inner),
        snapshot_taken: Arc::clone(&snapshot_taken),
        resume: Arc::clone(&resume),
    }));
    storage
        .store_retained(
            TOPIC,
            RetainedMessage::new(PublishPacket::new(TOPIC, &b"old"[..], QoS::AtMostOnce)),
        )
        .await
        .expect("store");
    let init_storage = Arc::clone(&storage);
    let init = tokio::spawn(async move { init_storage.initialize().await });
    snapshot_taken.notified().await;
    let remove_storage = Arc::clone(&storage);
    let mut remove = tokio::spawn(async move { remove_storage.remove_retained(TOPIC).await });
    let removed_during_load = tokio::time::timeout(Duration::from_millis(200), &mut remove).await;
    resume.notify_one();
    init.await.expect("join").expect("initialize");
    match removed_during_load {
        Ok(joined) => joined.expect("join").expect("remove"),
        Err(_) => remove.await.expect("join").expect("remove"),
    }
    let cached = storage.get_retained_matching(TOPIC).await.len();
    let stored = inner
        .get_retained_messages(TOPIC)
        .await
        .expect("backend")
        .len();
    assert_eq!(
        (cached, stored),
        (0, 0),
        "cache holds {cached} and backend holds {stored} retained messages after remove_retained returned"
    );
}
