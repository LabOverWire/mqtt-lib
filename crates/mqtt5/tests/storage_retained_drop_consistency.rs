#![cfg(feature = "broker")]
use mqtt5::broker::storage::{ClientSession, QueueHandle, QueuedMessage, RetainedMessage};
use mqtt5::broker::{FileBackend, MemoryBackend, Storage, StorageBackend};
use mqtt5::error::{MqttError, Result};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::future::Future;
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Waker};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

const TOPIC: &str = "rb/topic";

#[derive(Default)]
struct Control {
    fail_store: AtomicBool,
    panic_store: AtomicBool,
    fail_remove: AtomicBool,
    pend_store: AtomicBool,
    pend_remove: AtomicBool,
    pend_get: AtomicBool,
    pause_store: AtomicBool,
    detach_store: AtomicBool,
    detach_remove: AtomicBool,
    landed: Arc<Notify>,
    paused: Notify,
    resume: Notify,
}

struct Wrap {
    inner: Arc<MemoryBackend>,
    ctl: Arc<Control>,
}

impl StorageBackend for Wrap {
    fn queue_handle(&self, client_id: &str) -> QueueHandle {
        self.inner.queue_handle(client_id)
    }
    async fn store_retained_message(&self, topic: &str, message: RetainedMessage) -> Result<()> {
        if self.ctl.pend_store.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.ctl.detach_store.load(Ordering::SeqCst) {
            let inner = Arc::clone(&self.inner);
            let landed = Arc::clone(&self.ctl.landed);
            let topic = topic.to_string();
            return tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let stored = inner.store_retained_message(&topic, message).await;
                landed.notify_one();
                stored
            })
            .await
            .unwrap();
        }
        if self.ctl.pause_store.load(Ordering::SeqCst) {
            self.ctl.paused.notify_one();
            self.ctl.resume.notified().await;
        }
        assert!(
            !self.ctl.panic_store.load(Ordering::SeqCst),
            "backend store panicked"
        );
        if self.ctl.fail_store.load(Ordering::SeqCst) {
            return Err(MqttError::Io("store failed".into()));
        }
        self.inner.store_retained_message(topic, message).await
    }
    async fn get_retained_message(&self, topic: &str) -> Result<Option<RetainedMessage>> {
        if self.ctl.pend_get.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.inner.get_retained_message(topic).await
    }
    async fn remove_retained_message(&self, topic: &str) -> Result<()> {
        if self.ctl.pend_remove.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.ctl.detach_remove.load(Ordering::SeqCst) {
            let inner = Arc::clone(&self.inner);
            let landed = Arc::clone(&self.ctl.landed);
            let topic = topic.to_string();
            return tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let removed = inner.remove_retained_message(&topic).await;
                landed.notify_one();
                removed
            })
            .await
            .unwrap();
        }
        if self.ctl.fail_remove.load(Ordering::SeqCst) {
            return Err(MqttError::Io("remove failed".into()));
        }
        self.inner.remove_retained_message(topic).await
    }
    async fn remove_expired_retained_message(&self, topic: &str) -> Result<()> {
        self.inner.remove_expired_retained_message(topic).await
    }
    async fn get_retained_messages(&self, f: &str) -> Result<Vec<(String, RetainedMessage)>> {
        self.inner.get_retained_messages(f).await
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

const DEADLINE: Duration = Duration::from_secs(2);

fn poll_once_and_drop<F: Future>(fut: F) {
    let mut fut = pin!(fut);
    let mut cx = Context::from_waker(Waker::noop());
    assert!(fut.as_mut().poll(&mut cx).is_pending());
}

fn msg(payload: &'static [u8]) -> RetainedMessage {
    RetainedMessage::new(PublishPacket::new(TOPIC, payload, QoS::AtMostOnce))
}

fn setup() -> (Arc<Storage<Wrap>>, Arc<MemoryBackend>, Arc<Control>) {
    let inner = Arc::new(MemoryBackend::new());
    let ctl = Arc::new(Control::default());
    let storage = Arc::new(Storage::new(Wrap {
        inner: Arc::clone(&inner),
        ctl: Arc::clone(&ctl),
    }));
    (storage, inner, ctl)
}

async fn cached(storage: &Storage<Wrap>) -> Vec<Vec<u8>> {
    storage
        .get_retained_matching(TOPIC)
        .await
        .into_iter()
        .map(|(_, m)| m.payload)
        .collect()
}

async fn stored(inner: &MemoryBackend) -> Vec<Vec<u8>> {
    inner
        .get_retained_messages(TOPIC)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, m)| m.payload)
        .collect()
}

#[tokio::test]
async fn failed_store_restores_previous_entry() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.fail_store.store(true, Ordering::SeqCst);
    assert!(storage.store_retained(TOPIC, msg(b"v2")).await.is_err());
    assert_eq!(cached(&storage).await, vec![b"v1".to_vec()]);
    assert_eq!(stored(&inner).await, vec![b"v1".to_vec()]);
    assert_eq!(
        storage.get_retained(TOPIC).await.unwrap().payload,
        b"v1".to_vec()
    );
}

#[tokio::test]
async fn failed_store_on_new_topic_leaves_no_entry() {
    let (storage, inner, ctl) = setup();
    ctl.fail_store.store(true, Ordering::SeqCst);
    assert!(storage.store_retained(TOPIC, msg(b"v1")).await.is_err());
    assert!(cached(&storage).await.is_empty());
    assert!(stored(&inner).await.is_empty());
    assert!(storage.get_retained(TOPIC).await.is_none());
}

#[tokio::test]
async fn failed_remove_restores_entry() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.fail_remove.store(true, Ordering::SeqCst);
    assert!(storage.remove_retained(TOPIC).await.is_err());
    assert_eq!(cached(&storage).await, vec![b"v1".to_vec()]);
    assert_eq!(stored(&inner).await, vec![b"v1".to_vec()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reader_never_sees_value_of_failing_store() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.pause_store.store(true, Ordering::SeqCst);
    ctl.fail_store.store(true, Ordering::SeqCst);
    let writer = Arc::clone(&storage);
    let store = tokio::spawn(async move { writer.store_retained(TOPIC, msg(b"v2")).await });
    ctl.paused.notified().await;
    let reader = Arc::clone(&storage);
    let mut read = tokio::spawn(async move { cached(&reader).await });
    let during = tokio::time::timeout(Duration::from_millis(200), &mut read).await;
    ctl.resume.notify_one();
    assert!(store.await.unwrap().is_err());
    let seen = match during {
        Ok(v) => v.unwrap(),
        Err(_) => read.await.unwrap(),
    };
    assert_eq!(seen, vec![b"v1".to_vec()]);
    assert_eq!(stored(&inner).await, vec![b"v1".to_vec()]);
}

#[tokio::test]
async fn cancelled_store_leaves_cache_matching_backend() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.pend_store.store(true, Ordering::SeqCst);
    {
        let mut fut = pin!(storage.store_retained(TOPIC, msg(b"v2")));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }
    let c = cached(&storage).await;
    let s = stored(&inner).await;
    assert_eq!(
        c, s,
        "after a cancelled store_retained the cache holds {c:?} and the backend holds {s:?}"
    );
}

#[tokio::test]
async fn cancelled_remove_leaves_cache_matching_backend() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.pend_remove.store(true, Ordering::SeqCst);
    {
        let mut fut = pin!(storage.remove_retained(TOPIC));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }
    let c = cached(&storage).await;
    let s = stored(&inner).await;
    assert_eq!(
        c, s,
        "after a cancelled remove_retained the cache holds {c:?} and the backend holds {s:?}"
    );
}

async fn agreement(storage: &Storage<Wrap>, inner: &MemoryBackend) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let c = cached(storage).await;
        let s = stored(inner).await;
        if c == s || Instant::now() >= deadline {
            return (c, s);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_store_that_lands_later_is_served_from_cache() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_store.store(true, Ordering::SeqCst);
    poll_once_and_drop(storage.store_retained(TOPIC, msg(b"v2")));
    ctl.landed.notified().await;
    let (c, s) = agreement(&storage, &inner).await;
    assert_eq!(s, vec![b"v2".to_vec()]);
    assert_eq!(c, s, "after a cancelled store_retained that landed later the cache holds {c:?} and the backend holds {s:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_remove_that_lands_later_is_dropped_from_cache() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_remove.store(true, Ordering::SeqCst);
    poll_once_and_drop(storage.remove_retained(TOPIC));
    ctl.landed.notified().await;
    let (c, s) = agreement(&storage, &inner).await;
    assert!(s.is_empty());
    assert_eq!(c, s, "after a cancelled remove_retained that landed later the cache holds {c:?} and the backend holds {s:?}");
    assert!(storage.get_retained(TOPIC).await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_store_that_lands_later_is_served_by_get_retained() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_store.store(true, Ordering::SeqCst);
    poll_once_and_drop(storage.store_retained(TOPIC, msg(b"v2")));
    ctl.landed.notified().await;
    let deadline = Instant::now() + DEADLINE;
    let served = loop {
        let served = storage.get_retained(TOPIC).await.map(|m| m.payload);
        if served.as_deref() == Some(b"v2".as_slice()) || Instant::now() >= deadline {
            break served;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(stored(&inner).await, vec![b"v2".to_vec()]);
    assert_eq!(served, Some(b"v2".to_vec()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_before_cancelled_store_lands_then_cache_follows() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_store.store(true, Ordering::SeqCst);
    poll_once_and_drop(storage.store_retained(TOPIC, msg(b"v2")));
    let early = storage.get_retained(TOPIC).await.map(|m| m.payload);
    ctl.landed.notified().await;
    let (c, s) = agreement(&storage, &inner).await;
    assert_eq!(c, s, "early read saw {early:?}; after the cancelled store landed the cache holds {c:?} and the backend holds {s:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_before_cancelled_remove_lands_then_cache_follows() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_remove.store(true, Ordering::SeqCst);
    poll_once_and_drop(storage.remove_retained(TOPIC));
    let early = storage.get_retained(TOPIC).await.map(|m| m.payload);
    ctl.landed.notified().await;
    let (c, s) = agreement(&storage, &inner).await;
    assert_eq!(c, s, "early read saw {early:?}; after the cancelled remove landed the cache holds {c:?} and the backend holds {s:?}");
    assert!(storage.get_retained(TOPIC).await.is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_read_before_cancelled_store_lands_then_cache_follows() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_store.store(true, Ordering::SeqCst);
    poll_once_and_drop(storage.store_retained(TOPIC, msg(b"v2")));
    let early = cached(&storage).await;
    ctl.landed.notified().await;
    let (c, s) = agreement(&storage, &inner).await;
    assert_eq!(c, s, "early read saw {early:?}; after the cancelled store landed the cache holds {c:?} and the backend holds {s:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn matching_read_before_cancelled_remove_lands_then_cache_follows() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_remove.store(true, Ordering::SeqCst);
    poll_once_and_drop(storage.remove_retained(TOPIC));
    let early = cached(&storage).await;
    ctl.landed.notified().await;
    let (c, s) = agreement(&storage, &inner).await;
    assert_eq!(c, s, "early read saw {early:?}; after the cancelled remove landed the cache holds {c:?} and the backend holds {s:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_of_cached_topic_does_not_wait_for_a_pending_backend_call() {
    let (storage, _inner, ctl) = setup();
    storage
        .store_retained(
            "other",
            RetainedMessage::new(PublishPacket::new("other", &b"o1"[..], QoS::AtMostOnce)),
        )
        .await
        .unwrap();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.pend_store.store(true, Ordering::SeqCst);
    poll_once_and_drop(storage.store_retained(TOPIC, msg(b"v2")));
    ctl.pend_get.store(true, Ordering::SeqCst);
    let got = tokio::time::timeout(Duration::from_millis(500), storage.get_retained("other")).await;
    assert_eq!(got.ok().flatten().map(|m| m.payload), Some(b"o1".to_vec()));
    let got = tokio::time::timeout(
        Duration::from_millis(500),
        storage.get_retained_matching("other"),
    )
    .await;
    assert_eq!(got.ok().map(|v| v.len()), Some(1));
}

fn retained_files(path: &Path) -> usize {
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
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

async fn file_backend_read_right_after_cancelled_remove(read_matching: bool) {
    for round in 0..100 {
        let dir = tempfile::tempdir().unwrap();
        let storage = Storage::new(FileBackend::new(dir.path()).await.unwrap());
        storage
            .store_retained(
                TOPIC,
                RetainedMessage::new(PublishPacket::new(TOPIC, &b"v"[..], QoS::AtMostOnce)),
            )
            .await
            .unwrap();
        {
            let mut remove = pin!(storage.remove_retained(TOPIC));
            let mut cx = Context::from_waker(Waker::noop());
            let _ = remove.as_mut().poll(&mut cx);
        }
        if read_matching {
            storage.get_retained_matching(TOPIC).await;
        } else {
            storage.get_retained(TOPIC).await;
        }
        let deadline = Instant::now() + DEADLINE;
        let (cached, stored) = loop {
            let cached = storage.get_retained_matching(TOPIC).await.len();
            let stored = retained_files(dir.path());
            if cached == stored || Instant::now() >= deadline {
                break (cached, stored);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(cached, stored, "round {round}: after a cancelled remove_retained the cache holds {cached} and the files hold {stored}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_backend_get_retained_right_after_cancelled_remove() {
    file_backend_read_right_after_cancelled_remove(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_backend_matching_read_right_after_cancelled_remove() {
    file_backend_read_right_after_cancelled_remove(true).await;
}

#[tokio::test]
async fn panicking_backend_store_returns_error_and_keeps_cache() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.panic_store.store(true, Ordering::SeqCst);
    assert!(storage.store_retained(TOPIC, msg(b"v2")).await.is_err());
    ctl.panic_store.store(false, Ordering::SeqCst);
    assert_eq!(cached(&storage).await, vec![b"v1".to_vec()]);
    assert_eq!(stored(&inner).await, vec![b"v1".to_vec()]);
    storage.store_retained(TOPIC, msg(b"v3")).await.unwrap();
    assert_eq!(cached(&storage).await, vec![b"v3".to_vec()]);
}

const ORDER_ROUNDS: usize = 300;

async fn memory_storage_holds(storage: &Storage<MemoryBackend>) -> bool {
    !storage.get_retained_matching(TOPIC).await.is_empty()
}

async fn joined_store_then_remove_rounds() -> usize {
    let mut inverted = 0;
    for _ in 0..ORDER_ROUNDS {
        let storage = Storage::new(MemoryBackend::new());
        let (stored, removed) = tokio::join!(
            storage.store_retained(TOPIC, msg(b"v")),
            storage.remove_retained(TOPIC)
        );
        stored.unwrap();
        removed.unwrap();
        inverted += usize::from(memory_storage_holds(&storage).await);
    }
    inverted
}

async fn dropped_store_then_awaited_remove_rounds() -> usize {
    let mut inverted = 0;
    for _ in 0..ORDER_ROUNDS {
        let storage = Storage::new(MemoryBackend::new());
        {
            let mut store = pin!(storage.store_retained(TOPIC, msg(b"v")));
            let mut cx = Context::from_waker(Waker::noop());
            let _ = store.as_mut().poll(&mut cx);
        }
        storage.remove_retained(TOPIC).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        inverted += usize::from(memory_storage_holds(&storage).await);
    }
    inverted
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn joined_store_then_remove_ends_removed() {
    let inverted = tokio::spawn(joined_store_then_remove_rounds())
        .await
        .unwrap();
    assert_eq!(
        inverted, 0,
        "join!(store, remove) left the message stored in {inverted}/{ORDER_ROUNDS} rounds"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropped_store_then_awaited_remove_ends_removed() {
    let inverted = tokio::spawn(dropped_store_then_awaited_remove_rounds())
        .await
        .unwrap();
    assert_eq!(inverted, 0, "a dropped store then an awaited remove left the message stored in {inverted}/{ORDER_ROUNDS} rounds");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn call_dropped_while_waiting_for_the_write_lock_is_not_applied() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.pause_store.store(true, Ordering::SeqCst);
    let writer = Arc::clone(&storage);
    let holder = tokio::spawn(async move { writer.store_retained(TOPIC, msg(b"v2")).await });
    ctl.paused.notified().await;
    ctl.pause_store.store(false, Ordering::SeqCst);
    poll_once_and_drop(storage.remove_retained(TOPIC));
    ctl.resume.notify_one();
    holder.await.unwrap().unwrap();
    storage
        .store_retained(
            "barrier",
            RetainedMessage::new(PublishPacket::new("barrier", &b"b"[..], QoS::AtMostOnce)),
        )
        .await
        .unwrap();
    assert_eq!(cached(&storage).await, vec![b"v2".to_vec()]);
    assert_eq!(stored(&inner).await, vec![b"v2".to_vec()]);
}
