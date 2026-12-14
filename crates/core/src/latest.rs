use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Notify;

/// Single slot mailbox that only keeps the newest value.
///
/// Producers never block. If the consumer is slow, older values are replaced
/// and counted as dropped, so the consumer always works on fresh data.
pub struct Latest<T> {
    slot: Mutex<Option<T>>,
    notify: Notify,
    dropped: AtomicU64,
    closed: AtomicBool,
}

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Latest<T> {
    pub fn new() -> Self {
        Self {
            slot: Mutex::new(None),
            notify: Notify::new(),
            dropped: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        }
    }

    pub fn put(&self, value: T) {
        let old = self.slot.lock().replace(value);
        if old.is_some() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        self.notify.notify_one();
    }

    pub fn try_take(&self) -> Option<T> {
        self.slot.lock().take()
    }

    /// Wait for a value. Returns None once closed and empty.
    pub async fn take(&self) -> Option<T> {
        loop {
            if let Some(v) = self.try_take() {
                return Some(v);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            self.notify.notified().await;
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn keeps_only_newest() {
        let l = Latest::new();
        l.put(1);
        l.put(2);
        l.put(3);
        assert_eq!(l.take().await, Some(3));
        assert_eq!(l.dropped(), 2);
        assert_eq!(l.try_take(), None);
    }

    #[tokio::test]
    async fn wakes_waiting_consumer() {
        let l = Arc::new(Latest::new());
        let l2 = l.clone();
        let h = tokio::spawn(async move { l2.take().await });
        tokio::task::yield_now().await;
        l.put(42);
        assert_eq!(h.await.unwrap(), Some(42));
    }

    #[tokio::test]
    async fn close_ends_consumer() {
        let l: Arc<Latest<u8>> = Arc::new(Latest::new());
        let l2 = l.clone();
        let h = tokio::spawn(async move { l2.take().await });
        tokio::task::yield_now().await;
        l.close();
        assert_eq!(h.await.unwrap(), None);
    }
}
