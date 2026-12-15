use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct PacerConfig {
    /// Hard floor between two sent frames. Gemini Live accepts about 1 fps.
    pub min_interval: Duration,
    /// Lower floor for the first frame after one of our actions. That frame is
    /// what the model waits on before its next step, so it should not sit out
    /// the idle rate limit.
    pub action_interval: Duration,
    /// How long the screen must stay still before a changed frame counts as settled.
    pub settle: Duration,
    /// If the screen never settles (video, spinners), send anyway after this long.
    pub max_wait: Duration,
    /// Changes smaller than this fraction of tiles are ignored (cursor blink, clock).
    pub min_change: f32,
    /// Send a frame even without changes this often. None disables it.
    pub heartbeat: Option<Duration>,
}

impl Default for PacerConfig {
    fn default() -> Self {
        Self {
            min_interval: Duration::from_millis(1000),
            action_interval: Duration::from_millis(250),
            settle: Duration::from_millis(120),
            max_wait: Duration::from_millis(2000),
            min_change: 0.0005,
            heartbeat: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Send,
    Skip,
}

/// Decides which captured frames are worth sending to the model.
///
/// The model should see the screen once it has finished reacting to something,
/// not halfway through an animation, and it should see it as soon as possible
/// after one of our own actions.
#[derive(Debug)]
pub struct Pacer {
    cfg: PacerConfig,
    last_sent: Option<Instant>,
    /// First unsent change since the last send.
    pending_since: Option<Instant>,
    last_change: Option<Instant>,
    /// Set by an action, cleared once a frame after it goes out.
    action_at: Option<Instant>,
    force: bool,
}

impl Pacer {
    pub fn new(cfg: PacerConfig) -> Self {
        Self {
            cfg,
            last_sent: None,
            pending_since: None,
            last_change: None,
            action_at: None,
            force: true,
        }
    }

    pub fn config(&self) -> &PacerConfig {
        &self.cfg
    }

    /// The engine just performed an input action.
    pub fn on_action(&mut self, at: Instant) {
        self.action_at = Some(at);
    }

    /// Send the next frame no matter what (new session, model asked for a look).
    pub fn force_next(&mut self) {
        self.force = true;
    }

    pub fn action_pending(&self) -> bool {
        self.action_at.is_some()
    }

    pub fn on_frame(&mut self, now: Instant, change_fraction: f32) -> Decision {
        if change_fraction > self.cfg.min_change {
            self.last_change = Some(now);
            self.pending_since.get_or_insert(now);
        }

        let floor = if self.action_at.is_some() {
            self.cfg.action_interval.min(self.cfg.min_interval)
        } else {
            self.cfg.min_interval
        };
        let rate_ok = self
            .last_sent
            .is_none_or(|t| now.duration_since(t) >= floor);
        if !rate_ok {
            return Decision::Skip;
        }

        if self.force {
            return self.sent(now);
        }

        if let Some(since) = self.pending_since {
            let settled = self
                .last_change
                .is_some_and(|c| now.duration_since(c) >= self.cfg.settle);
            let starved = now.duration_since(since) >= self.cfg.max_wait;
            if settled || starved {
                return self.sent(now);
            }
            return Decision::Skip;
        }

        // Our action produced no visible change. Show the model the unchanged
        // screen once so it knows the action landed on nothing.
        if let Some(at) = self.action_at {
            if now.duration_since(at) >= self.cfg.settle * 4 {
                return self.sent(now);
            }
        }

        if let (Some(hb), Some(last)) = (self.cfg.heartbeat, self.last_sent) {
            if now.duration_since(last) >= hb {
                return self.sent(now);
            }
        }

        Decision::Skip
    }

    fn sent(&mut self, now: Instant) -> Decision {
        self.last_sent = Some(now);
        self.pending_since = None;
        self.action_at = None;
        self.force = false;
        Decision::Send
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn pacer() -> (Pacer, Instant) {
        let cfg = PacerConfig {
            min_interval: ms(500),
            action_interval: ms(200),
            settle: ms(100),
            max_wait: ms(1000),
            min_change: 0.0,
            heartbeat: None,
        };
        (Pacer::new(cfg), Instant::now())
    }

    #[test]
    fn first_frame_goes_out() {
        let (mut p, t) = pacer();
        assert_eq!(p.on_frame(t, 0.0), Decision::Send);
    }

    #[test]
    fn static_screen_sends_nothing() {
        let (mut p, t) = pacer();
        p.on_frame(t, 0.0);
        for i in 1..100 {
            assert_eq!(p.on_frame(t + ms(i * 50), 0.0), Decision::Skip);
        }
    }

    #[test]
    fn waits_for_settle() {
        let (mut p, t) = pacer();
        p.on_frame(t, 0.0);
        assert_eq!(p.on_frame(t + ms(600), 0.2), Decision::Skip);
        assert_eq!(p.on_frame(t + ms(650), 0.0), Decision::Skip);
        assert_eq!(p.on_frame(t + ms(710), 0.0), Decision::Send);
    }

    #[test]
    fn respects_min_interval() {
        let (mut p, t) = pacer();
        p.on_frame(t, 0.0);
        p.on_frame(t + ms(10), 0.5);
        assert_eq!(p.on_frame(t + ms(200), 0.0), Decision::Skip);
        assert_eq!(p.on_frame(t + ms(500), 0.0), Decision::Send);
    }

    #[test]
    fn constant_motion_is_not_starved() {
        let (mut p, t) = pacer();
        p.on_frame(t, 0.0);
        let mut sent = 0;
        for i in 1..=60 {
            if p.on_frame(t + ms(i * 33), 0.3) == Decision::Send {
                sent += 1;
            }
        }
        assert!(sent >= 1, "should send while the screen keeps moving");
    }

    #[test]
    fn no_op_action_still_reports_back() {
        let (mut p, t) = pacer();
        p.on_frame(t, 0.0);
        p.on_action(t + ms(600));
        assert_eq!(p.on_frame(t + ms(650), 0.0), Decision::Skip);
        assert_eq!(p.on_frame(t + ms(1100), 0.0), Decision::Send);
        assert!(!p.action_pending());
    }

    #[test]
    fn frame_after_action_skips_the_idle_rate_limit() {
        let (mut p, t) = pacer();
        p.on_frame(t, 0.0);
        p.on_action(t + ms(50));
        p.on_frame(t + ms(60), 0.3);
        assert_eq!(p.on_frame(t + ms(150), 0.0), Decision::Skip);
        assert_eq!(p.on_frame(t + ms(200), 0.0), Decision::Send);
    }

    #[test]
    fn heartbeat_fires() {
        let (mut p, t) = pacer();
        p.cfg.heartbeat = Some(ms(2000));
        p.on_frame(t, 0.0);
        assert_eq!(p.on_frame(t + ms(1999), 0.0), Decision::Skip);
        assert_eq!(p.on_frame(t + ms(2000), 0.0), Decision::Send);
    }
}
