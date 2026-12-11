#![cfg(feature = "broker")]
use mqtt5::broker::storage::{ClientSession, QueueHandle, QueuedMessage, RetainedMessage};
use mqtt5::broker::{MemoryBackend, Storage, StorageBackend};
use mqtt5::error::Result;
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, SystemTime};

const TOPIC: &str = "race/topic";
const ROUNDS: u64 = 200_000;
const STORE_ROUNDS: usize = 100_000;

fn message(topic: &str, payload: &'static [u8]) -> RetainedMessage {
    RetainedMessage::new(PublishPacket::new(topic, payload, QoS::AtMostOnce))
}

fn expired(topic: &str) -> RetainedMessage {
    let mut packet = PublishPacket::new(topic, &b"old"[..], QoS::AtMostOnce);
    packet.properties.set_message_expiry_interval(1);
    let mut message = RetainedMessage::new(packet);
    message.expires_at = Some(SystemTime::now() - Duration::from_secs(10));
    message
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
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

#[test]
fn removed_retained_message_stays_out_of_the_cache() {
    let storage = Arc::new(Storage::new(MemoryBackend::new()));
    let reader_storage = Arc::clone(&storage);
    let stop = Arc::new(AtomicBool::new(false));
    let reader_stop = Arc::clone(&stop);
    let reader = std::thread::spawn(move || {
        let rt = runtime();
        while !reader_stop.load(Ordering::Relaxed) {
            rt.block_on(reader_storage.get_retained(TOPIC));
        }
    });
    let rt = runtime();
    let resurrected = (0..ROUNDS)
        .filter(|_| {
            rt.block_on(storage.store_retained(TOPIC, message(TOPIC, b"fresh")))
                .unwrap();
            rt.block_on(storage.remove_retained(TOPIC)).unwrap();
            let survived = !rt.block_on(storage.get_retained_matching(TOPIC)).is_empty();
            rt.block_on(storage.remove_retained(TOPIC)).unwrap();
            survived
        })
        .count();
    stop.store(true, Ordering::Relaxed);
    reader.join().unwrap();
    assert_eq!(
        resurrected, 0,
        "removed retained message was back in the cache {resurrected}/{ROUNDS} times"
    );
}

fn store_each_round(
    storage: Arc<Storage<SharedMemory>>,
    barrier: Arc<Barrier>,
    payload: &'static [u8],
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let rt = runtime();
        for _ in 0..STORE_ROUNDS {
            barrier.wait();
            rt.block_on(storage.store_retained(TOPIC, message(TOPIC, payload)))
                .unwrap();
            barrier.wait();
            barrier.wait();
        }
    })
}

#[test]
fn concurrent_stores_leave_cache_and_backend_agreeing() {
    let backend = Arc::new(MemoryBackend::new());
    let storage = Arc::new(Storage::new(SharedMemory(Arc::clone(&backend))));
    let barrier = Arc::new(Barrier::new(3));
    let first = store_each_round(Arc::clone(&storage), Arc::clone(&barrier), b"first");
    let second = store_each_round(Arc::clone(&storage), Arc::clone(&barrier), b"second");
    let rt = runtime();
    let diverged = (0..STORE_ROUNDS)
        .filter(|_| {
            barrier.wait();
            barrier.wait();
            let cached = rt
                .block_on(storage.get_retained_matching(TOPIC))
                .into_iter()
                .map(|(_, message)| message.payload)
                .collect::<Vec<_>>();
            let stored = rt
                .block_on(backend.get_retained_messages(TOPIC))
                .unwrap()
                .into_iter()
                .map(|(_, message)| message.payload)
                .collect::<Vec<_>>();
            barrier.wait();
            cached != stored
        })
        .count();
    first.join().unwrap();
    second.join().unwrap();
    assert_eq!(
        diverged, 0,
        "cache and backend held different retained messages {diverged}/{STORE_ROUNDS} times"
    );
}

#[tokio::test]
async fn matching_does_not_return_expired_retained_messages() {
    let storage = Storage::new(MemoryBackend::new());
    storage
        .store_retained("a/expired", expired("a/expired"))
        .await
        .expect("store");
    storage
        .store_retained("a/fresh", message("a/fresh", b"new"))
        .await
        .expect("store");
    let topics: Vec<String> = storage
        .get_retained_matching("#")
        .await
        .into_iter()
        .map(|(topic, _)| topic)
        .collect();
    assert_eq!(topics, vec!["a/fresh".to_string()]);
}
