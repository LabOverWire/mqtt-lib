#![cfg(feature = "broker")]
use mqtt5::broker::storage::{ClientSession, QueueHandle, QueuedMessage, RetainedMessage};
use mqtt5::broker::{MemoryBackend, Storage, StorageBackend};
use mqtt5::error::{MqttError, Result};
use mqtt5::packet::publish::PublishPacket;
use mqtt5::QoS;
use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Waker};
use std::time::Duration;
use tokio::sync::Notify;

const TOPIC: &str = "rb/topic";

#[derive(Default)]
struct Control {
    fail_store: AtomicBool,
    fail_remove: AtomicBool,
    pend_store: AtomicBool,
    pend_remove: AtomicBool,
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
            tokio::spawn(async move {
                inner.store_retained_message(&topic, message).await.unwrap();
                landed.notify_one();
            });
            return std::future::pending::<Result<()>>().await;
        }
        if self.ctl.pause_store.load(Ordering::SeqCst) {
            self.ctl.paused.notify_one();
            self.ctl.resume.notified().await;
        }
        if self.ctl.fail_store.load(Ordering::SeqCst) {
            return Err(MqttError::Io("store failed".into()));
        }
        self.inner.store_retained_message(topic, message).await
    }
    async fn get_retained_message(&self, topic: &str) -> Result<Option<RetainedMessage>> {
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
            tokio::spawn(async move {
                inner.remove_retained_message(&topic).await.unwrap();
                landed.notify_one();
            });
            return std::future::pending::<Result<()>>().await;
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

#[tokio::test]
async fn cancelled_store_that_lands_later_is_served_from_cache() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_store.store(true, Ordering::SeqCst);
    {
        let mut fut = pin!(storage.store_retained(TOPIC, msg(b"v2")));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }
    ctl.landed.notified().await;
    let c = cached(&storage).await;
    let s = stored(&inner).await;
    assert_eq!(s, vec![b"v2".to_vec()]);
    assert_eq!(c, s, "after a cancelled store_retained that landed later the cache holds {c:?} and the backend holds {s:?}");
    assert_eq!(
        storage.get_retained(TOPIC).await.unwrap().payload,
        b"v2".to_vec()
    );
}

#[tokio::test]
async fn cancelled_remove_that_lands_later_is_dropped_from_cache() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_remove.store(true, Ordering::SeqCst);
    {
        let mut fut = pin!(storage.remove_retained(TOPIC));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }
    ctl.landed.notified().await;
    let c = cached(&storage).await;
    let s = stored(&inner).await;
    assert!(s.is_empty());
    assert_eq!(c, s, "after a cancelled remove_retained that landed later the cache holds {c:?} and the backend holds {s:?}");
    assert!(storage.get_retained(TOPIC).await.is_none());
}

#[tokio::test]
async fn cancelled_store_that_lands_later_is_served_by_get_retained() {
    let (storage, inner, ctl) = setup();
    storage.store_retained(TOPIC, msg(b"v1")).await.unwrap();
    ctl.detach_store.store(true, Ordering::SeqCst);
    {
        let mut fut = pin!(storage.store_retained(TOPIC, msg(b"v2")));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }
    ctl.landed.notified().await;
    let served = storage.get_retained(TOPIC).await.map(|m| m.payload);
    assert_eq!(stored(&inner).await, vec![b"v2".to_vec()]);
    assert_eq!(served, Some(b"v2".to_vec()));
}
