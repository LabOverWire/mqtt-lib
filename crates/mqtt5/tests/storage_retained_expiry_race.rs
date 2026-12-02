#![cfg(feature = "broker")]
use mqtt5::broker::storage::{ClientSession, QueueHandle, QueuedMessage, RetainedMessage};
use mqtt5::broker::{FileBackend, MemoryBackend, Storage, StorageBackend};
use mqtt5::error::Result;
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TOPIC: &str = "race/topic";
const BACKEND_ROUNDS: u64 = 200_000;
const STORAGE_ROUNDS: u64 = 100_000;

fn expired() -> RetainedMessage {
    let mut packet = PublishPacket::new(TOPIC, &b"old"[..], QoS::AtMostOnce);
    packet.properties.set_message_expiry_interval(1);
    let mut message = RetainedMessage::new(packet);
    let past = SystemTime::now() - Duration::from_secs(100);
    message.stored_at_secs = past.duration_since(UNIX_EPOCH).unwrap().as_secs();
    message.expires_at = Some(past + Duration::from_secs(1));
    assert!(message.is_expired());
    message
}

fn fresh() -> RetainedMessage {
    RetainedMessage::new(PublishPacket::new(TOPIC, &b"fresh"[..], QoS::AtMostOnce))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn count_losses<W, R>(write_round: W, read_once: R, rounds: u64) -> u64
where
    W: Fn(&tokio::runtime::Runtime) -> bool + Send + 'static,
    R: Fn(&tokio::runtime::Runtime) + Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let reader = std::thread::spawn(move || {
        let rt = runtime();
        while !reader_stop.load(Ordering::Relaxed) {
            read_once(&rt);
        }
    });
    let writer = std::thread::spawn(move || {
        let rt = runtime();
        (0..rounds).filter(|_| !write_round(&rt)).count() as u64
    });
    let lost = writer.join().unwrap();
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    lost
}

fn backend_writer(backend: Arc<MemoryBackend>) -> impl Fn(&tokio::runtime::Runtime) -> bool {
    move |rt| {
        rt.block_on(backend.store_retained_message(TOPIC, expired()))
            .unwrap();
        rt.block_on(backend.store_retained_message(TOPIC, fresh()))
            .unwrap();
        !rt.block_on(backend.get_retained_messages(TOPIC))
            .unwrap()
            .is_empty()
    }
}

#[test]
fn memory_backend_get_keeps_newer_retained_message() {
    let backend = Arc::new(MemoryBackend::new());
    let reader_backend = Arc::clone(&backend);
    let lost = count_losses(
        backend_writer(backend),
        move |rt| {
            rt.block_on(reader_backend.get_retained_message(TOPIC))
                .unwrap();
        },
        BACKEND_ROUNDS,
    );
    assert_eq!(
        lost, 0,
        "get_retained_message removed a fresh retained message {lost}/{BACKEND_ROUNDS} times"
    );
}

#[test]
fn control_memory_backend_with_non_removing_reader() {
    let backend = Arc::new(MemoryBackend::new());
    let reader_backend = Arc::clone(&backend);
    let lost = count_losses(
        backend_writer(backend),
        move |rt| {
            rt.block_on(reader_backend.get_retained_messages(TOPIC))
                .unwrap();
        },
        BACKEND_ROUNDS,
    );
    assert_eq!(
        lost, 0,
        "fresh retained message missing {lost}/{BACKEND_ROUNDS} times without a removing reader"
    );
}

#[test]
fn memory_backend_expired_removal_keeps_newer_retained_message() {
    let backend = Arc::new(MemoryBackend::new());
    let reader = Arc::clone(&backend);
    let lost = count_losses(
        backend_writer(backend),
        move |rt| {
            rt.block_on(reader.remove_expired_retained_message(TOPIC))
                .unwrap();
        },
        BACKEND_ROUNDS,
    );
    assert_eq!(
        lost, 0,
        "expired-only removal deleted a fresh retained message {lost}/{BACKEND_ROUNDS} times"
    );
}

struct SharedMemory(Arc<MemoryBackend>);

impl StorageBackend for SharedMemory {
    fn queue_handle(&self, client_id: &str) -> QueueHandle {
        self.0.queue_handle(client_id)
    }

    async fn store_retained_message(&self, topic: &str, message: RetainedMessage) -> Result<()> {
        self.0.store_retained_message(topic, message).await
    }

    async fn get_retained_message(&self, topic: &str) -> Result<Option<RetainedMessage>> {
        self.0.get_retained_message(topic).await
    }

    async fn remove_retained_message(&self, topic: &str) -> Result<()> {
        self.0.remove_retained_message(topic).await
    }

    async fn remove_expired_retained_message(&self, topic: &str) -> Result<()> {
        self.0.remove_expired_retained_message(topic).await
    }

    async fn get_retained_messages(
        &self,
        topic_filter: &str,
    ) -> Result<Vec<(String, RetainedMessage)>> {
        self.0.get_retained_messages(topic_filter).await
    }

    async fn store_session(&self, session: ClientSession) -> Result<()> {
        self.0.store_session(session).await
    }

    async fn get_session(&self, client_id: &str) -> Result<Option<ClientSession>> {
        self.0.get_session(client_id).await
    }

    async fn remove_session(&self, client_id: &str) -> Result<()> {
        self.0.remove_session(client_id).await
    }

    async fn queue_message(&self, message: QueuedMessage) -> Result<()> {
        self.0.queue_message(message).await
    }

    async fn get_queued_messages(&self, client_id: &str) -> Result<Vec<QueuedMessage>> {
        self.0.get_queued_messages(client_id).await
    }

    async fn remove_queued_messages(&self, client_id: &str) -> Result<()> {
        self.0.remove_queued_messages(client_id).await
    }

    async fn cleanup_expired(&self) -> Result<()> {
        self.0.cleanup_expired().await
    }
}

fn shared_storage() -> (Arc<Storage<SharedMemory>>, Arc<MemoryBackend>) {
    let backend = Arc::new(MemoryBackend::new());
    let storage = Arc::new(Storage::new(SharedMemory(Arc::clone(&backend))));
    (storage, backend)
}

fn storage_writer(
    storage: Arc<Storage<SharedMemory>>,
    backend: Arc<MemoryBackend>,
) -> impl Fn(&tokio::runtime::Runtime) -> bool {
    move |rt| {
        rt.block_on(storage.store_retained(TOPIC, expired()))
            .unwrap();
        rt.block_on(storage.store_retained(TOPIC, fresh())).unwrap();
        let cached = !rt.block_on(storage.get_retained_matching(TOPIC)).is_empty();
        let stored = !rt
            .block_on(backend.get_retained_messages(TOPIC))
            .unwrap()
            .is_empty();
        cached && stored
    }
}

#[test]
fn storage_get_retained_keeps_newer_retained_message() {
    let (storage, backend) = shared_storage();
    let reader_storage = Arc::clone(&storage);
    let lost = count_losses(
        storage_writer(storage, backend),
        move |rt| {
            rt.block_on(reader_storage.get_retained(TOPIC));
        },
        STORAGE_ROUNDS,
    );
    assert_eq!(
        lost, 0,
        "Storage::get_retained removed a fresh retained message {lost}/{STORAGE_ROUNDS} times"
    );
}

#[test]
fn control_storage_with_non_removing_reader() {
    let (storage, backend) = shared_storage();
    let reader_storage = Arc::clone(&storage);
    let lost = count_losses(
        storage_writer(storage, backend),
        move |rt| {
            rt.block_on(reader_storage.get_retained_matching(TOPIC));
        },
        STORAGE_ROUNDS,
    );
    assert_eq!(
        lost, 0,
        "fresh retained message missing {lost}/{STORAGE_ROUNDS} times without a removing reader"
    );
}

struct StoreAsTheReadMessageExpires(Arc<FileBackend>);

impl StorageBackend for StoreAsTheReadMessageExpires {
    fn queue_handle(&self, client_id: &str) -> QueueHandle {
        self.0.queue_handle(client_id)
    }

    async fn store_retained_message(&self, topic: &str, message: RetainedMessage) -> Result<()> {
        self.0.store_retained_message(topic, message).await
    }

    async fn get_retained_message(&self, topic: &str) -> Result<Option<RetainedMessage>> {
        let read = self.0.get_retained_message(topic).await?;
        if let Some(deadline) = read.as_ref().and_then(|message| message.expires_at) {
            while SystemTime::now() <= deadline {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            self.0.store_retained_message(topic, fresh()).await?;
        }
        Ok(read)
    }

    async fn remove_retained_message(&self, topic: &str) -> Result<()> {
        self.0.remove_retained_message(topic).await
    }

    async fn get_retained_messages(
        &self,
        topic_filter: &str,
    ) -> Result<Vec<(String, RetainedMessage)>> {
        self.0.get_retained_messages(topic_filter).await
    }

    async fn store_session(&self, session: ClientSession) -> Result<()> {
        self.0.store_session(session).await
    }

    async fn get_session(&self, client_id: &str) -> Result<Option<ClientSession>> {
        self.0.get_session(client_id).await
    }

    async fn remove_session(&self, client_id: &str) -> Result<()> {
        self.0.remove_session(client_id).await
    }

    async fn queue_message(&self, message: QueuedMessage) -> Result<()> {
        self.0.queue_message(message).await
    }

    async fn get_queued_messages(&self, client_id: &str) -> Result<Vec<QueuedMessage>> {
        self.0.get_queued_messages(client_id).await
    }

    async fn remove_queued_messages(&self, client_id: &str) -> Result<()> {
        self.0.remove_queued_messages(client_id).await
    }

    async fn cleanup_expired(&self) -> Result<()> {
        self.0.cleanup_expired().await
    }
}

fn expiring_in_a_second() -> RetainedMessage {
    let mut packet = PublishPacket::new(TOPIC, &b"old"[..], QoS::AtMostOnce);
    packet.properties.set_message_expiry_interval(1);
    RetainedMessage::new(packet)
}

async fn stored_payload(backend: &FileBackend) -> Option<Vec<u8>> {
    backend
        .get_retained_message(TOPIC)
        .await
        .expect("read retained")
        .map(|message| message.payload)
}

#[tokio::test]
async fn default_expired_removal_keeps_a_message_stored_as_the_read_one_expires() {
    let dir = tempfile::tempdir().expect("temp dir");
    let backend = Arc::new(FileBackend::new(dir.path()).await.expect("backend"));
    backend
        .store_retained_message(TOPIC, expiring_in_a_second())
        .await
        .expect("store expiring");
    let wrapper = StoreAsTheReadMessageExpires(Arc::clone(&backend));
    wrapper
        .remove_expired_retained_message(TOPIC)
        .await
        .expect("remove expired");
    let left = stored_payload(&backend).await;
    backend.shutdown().await.expect("shutdown");
    assert_eq!(left.as_deref(), Some(&b"fresh"[..]));
}
