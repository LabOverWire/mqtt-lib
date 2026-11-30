use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::futures::Notified;
use tokio::sync::Notify;

#[derive(Default)]
struct Shared {
    count: AtomicUsize,
    released: Notify,
}

#[derive(Clone, Default)]
pub(crate) struct PendingConnections {
    shared: Arc<Shared>,
}

impl PendingConnections {
    pub(crate) fn try_admit(&self, limit: usize) -> Option<PendingConnection> {
        self.admit_while(|count| count < limit)
    }

    #[cfg(feature = "transport-quic")]
    pub(crate) fn try_admit_within_half(&self, limit: usize) -> Option<PendingConnection> {
        self.admit_while(|count| (count + 1) * 2 <= limit)
    }

    fn admit_while(&self, allowed: impl Fn(usize) -> bool) -> Option<PendingConnection> {
        self.shared
            .count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                allowed(count).then_some(count + 1)
            })
            .ok()?;
        Some(PendingConnection {
            shared: Arc::clone(&self.shared),
        })
    }

    pub(crate) fn has_room(&self, limit: usize) -> bool {
        self.shared.count.load(Ordering::Acquire) < limit
    }

    pub(crate) fn released(&self) -> Notified<'_> {
        self.shared.released.notified()
    }
}

pub(crate) struct PendingConnection {
    shared: Arc<Shared>,
}

impl Drop for PendingConnection {
    fn drop(&mut self) {
        self.shared.count.fetch_sub(1, Ordering::AcqRel);
        self.shared.released.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn admits_up_to_the_limit_and_frees_a_slot_on_drop() {
        let pending = PendingConnections::default();
        let first = pending.try_admit(2);
        let second = pending.try_admit(2);
        assert!(first.is_some());
        assert!(second.is_some());
        assert!(pending.try_admit(2).is_none());
        assert!(!pending.has_room(2));
        drop(first);
        assert!(pending.has_room(2));
        assert!(pending.try_admit(2).is_some());
    }

    #[test]
    fn a_lower_limit_applies_to_the_next_admission() {
        let pending = PendingConnections::default();
        let held = [pending.try_admit(3), pending.try_admit(3)];
        assert!(held.iter().all(Option::is_some));
        assert!(pending.try_admit(2).is_none());
        assert!(pending.try_admit(3).is_some());
    }

    #[cfg(feature = "transport-quic")]
    #[test]
    fn admits_within_half_only_up_to_half_the_limit() {
        let pending = PendingConnections::default();
        assert!(pending.try_admit_within_half(1).is_none());
        let first = pending.try_admit_within_half(4);
        assert!(first.is_some());
        let second = pending.try_admit_within_half(4);
        assert!(second.is_some());
        assert!(pending.try_admit_within_half(4).is_none());
        assert!(pending.try_admit_within_half(5).is_none());
        assert!(pending.try_admit(4).is_some());
        drop(second);
        assert!(pending.try_admit_within_half(4).is_some());
    }

    #[tokio::test]
    async fn a_release_wakes_a_waiter_enabled_before_it() {
        let pending = PendingConnections::default();
        let held = pending.try_admit(1);
        assert!(held.is_some());
        let released = pending.released();
        tokio::pin!(released);
        released.as_mut().enable();
        assert!(pending.try_admit(1).is_none());
        drop(held);
        tokio::time::timeout(Duration::from_secs(1), released)
            .await
            .expect("the release woke the waiter");
        assert!(pending.try_admit(1).is_some());
    }
}
