use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

#[derive(Clone, Default)]
pub(crate) struct PendingConnections {
    count: Arc<AtomicUsize>,
}

impl PendingConnections {
    pub(crate) fn try_admit(&self, limit: usize) -> Option<PendingConnection> {
        self.count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < limit).then_some(count + 1)
            })
            .ok()?;
        Some(PendingConnection {
            count: Arc::clone(&self.count),
        })
    }
}

pub(crate) struct PendingConnection {
    count: Arc<AtomicUsize>,
}

impl Drop for PendingConnection {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admits_up_to_the_limit_and_frees_a_slot_on_drop() {
        let pending = PendingConnections::default();
        let first = pending.try_admit(2);
        let second = pending.try_admit(2);
        assert!(first.is_some());
        assert!(second.is_some());
        assert!(pending.try_admit(2).is_none());
        drop(first);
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
}
