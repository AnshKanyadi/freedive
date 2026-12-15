//! Double Escape kill switch: the detector and the signal the engine listens to.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Shared between the key watcher, the engine and its executor.
#[derive(Debug, Default)]
pub struct KillSignal {
    fired: AtomicBool,
    notify: Notify,
    /// When the engine itself last pressed Escape. The watcher sees synthetic
    /// presses too, and a model pressing Escape must not end its own session.
    synthetic_escape: Mutex<Option<Instant>>,
}

impl KillSignal {
    pub fn fire(&self) {
        self.fired.store(true, Ordering::Release);
        self.notify.notify_waiters();
        self.notify.notify_one();
    }

    pub fn fired(&self) -> bool {
        self.fired.load(Ordering::Acquire)
    }

    pub async fn wait(&self) {
        while !self.fired() {
            self.notify.notified().await;
        }
    }

    pub fn note_synthetic_escape(&self, at: Instant) {
        *self.synthetic_escape.lock() = Some(at);
    }

    pub fn synthetic_escape(&self) -> Option<Instant> {
        *self.synthetic_escape.lock()
    }
}

/// Turns polled key state into "pressed twice quickly".
#[derive(Debug)]
pub struct DoubleTap {
    window: Duration,
    /// Presses this soon after a synthetic one are ours, not the user's.
    synthetic_grace: Duration,
    was_down: bool,
    last_press: Option<Instant>,
}

impl Default for DoubleTap {
    fn default() -> Self {
        Self::new(Duration::from_millis(500))
    }
}

impl DoubleTap {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            synthetic_grace: Duration::from_millis(300),
            was_down: false,
            last_press: None,
        }
    }

    /// Feeds one sample of the key state. Returns true when the second press
    /// of a double tap lands.
    pub fn sample(&mut self, now: Instant, down: bool, synthetic_at: Option<Instant>) -> bool {
        let pressed = down && !self.was_down;
        self.was_down = down;
        if !pressed {
            return false;
        }
        let ours =
            synthetic_at.is_some_and(|t| now.saturating_duration_since(t) < self.synthetic_grace);
        if ours {
            self.last_press = None;
            return false;
        }
        if self
            .last_press
            .is_some_and(|t| now.duration_since(t) <= self.window)
        {
            self.last_press = None;
            return true;
        }
        self.last_press = Some(now);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Feeds (time, down) samples and returns the times at which it fired.
    fn run(samples: &[(u64, bool)], synthetic: Option<u64>) -> Vec<u64> {
        let t0 = Instant::now();
        let mut d = DoubleTap::default();
        samples
            .iter()
            .filter(|(t, down)| d.sample(t0 + ms(*t), *down, synthetic.map(|s| t0 + ms(s))))
            .map(|(t, _)| *t)
            .collect()
    }

    #[test]
    fn two_quick_presses_fire() {
        let s = [(0, true), (80, false), (300, true), (380, false)];
        assert_eq!(run(&s, None), vec![300]);
    }

    #[test]
    fn holding_the_key_is_one_press() {
        let s = [(0, true), (100, true), (200, true), (300, true)];
        assert!(run(&s, None).is_empty());
    }

    #[test]
    fn slow_presses_do_not_fire() {
        let s = [(0, true), (50, false), (700, true), (750, false)];
        assert!(run(&s, None).is_empty());
    }

    #[test]
    fn a_third_press_starts_over() {
        let s = [
            (0, true),
            (50, false),
            (200, true),
            (250, false),
            (400, true),
            (450, false),
        ];
        assert_eq!(run(&s, None), vec![200]);
    }

    #[test]
    fn our_own_escape_is_ignored() {
        // The engine pressed Escape at 290, so the press seen at 300 is ours.
        let s = [(0, true), (50, false), (300, true), (350, false)];
        assert!(run(&s, Some(290)).is_empty());
    }

    #[tokio::test]
    async fn signal_wakes_waiters() {
        let k = std::sync::Arc::new(KillSignal::default());
        let w = tokio::spawn({
            let k = k.clone();
            async move { k.wait().await }
        });
        tokio::task::yield_now().await;
        k.fire();
        tokio::time::timeout(ms(500), w).await.unwrap().unwrap();
        assert!(k.fired());
    }
}
