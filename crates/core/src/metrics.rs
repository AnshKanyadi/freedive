use hdrhistogram::Histogram;
use parking_lot::Mutex;
use std::fmt::Write;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Capture,
    Diff,
    Encode,
    /// Captured to handed to the model adapter.
    FrameAge,
    /// Frame sent to tool call received.
    Think,
    Execute,
    /// Action done to the next frame handed to the model.
    ActionToFrame,
    /// User finished a request to first input event.
    CommandToAction,
}

impl Stage {
    pub const ALL: [Stage; 8] = [
        Stage::Capture,
        Stage::Diff,
        Stage::Encode,
        Stage::FrameAge,
        Stage::Think,
        Stage::Execute,
        Stage::ActionToFrame,
        Stage::CommandToAction,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Stage::Capture => "capture",
            Stage::Diff => "diff",
            Stage::Encode => "encode",
            Stage::FrameAge => "frame age",
            Stage::Think => "model think",
            Stage::Execute => "execute",
            Stage::ActionToFrame => "action to frame",
            Stage::CommandToAction => "command to action",
        }
    }
}

/// Latency histograms in microseconds, one per stage.
pub struct Metrics {
    hists: Mutex<Vec<Histogram<u64>>>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    pub fn new() -> Self {
        let hists = Stage::ALL
            .iter()
            .map(|_| Histogram::new_with_bounds(1, 600_000_000, 3).expect("valid bounds"))
            .collect();
        Self {
            hists: Mutex::new(hists),
        }
    }

    fn idx(stage: Stage) -> usize {
        Stage::ALL.iter().position(|s| *s == stage).unwrap()
    }

    pub fn record(&self, stage: Stage, d: Duration) {
        let us = (d.as_micros() as u64).clamp(1, 600_000_000);
        let _ = self.hists.lock()[Self::idx(stage)].record(us);
    }

    pub fn count(&self, stage: Stage) -> u64 {
        self.hists.lock()[Self::idx(stage)].len()
    }

    /// Value at a percentile, in microseconds.
    pub fn percentile(&self, stage: Stage, p: f64) -> u64 {
        self.hists.lock()[Self::idx(stage)].value_at_quantile(p / 100.0)
    }

    pub fn report(&self) -> String {
        let hists = self.hists.lock();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{:<18} {:>7} {:>10} {:>10} {:>10} {:>10}",
            "stage", "n", "p50 ms", "p90 ms", "p99 ms", "max ms"
        );
        for (stage, h) in Stage::ALL.iter().zip(hists.iter()) {
            if h.is_empty() {
                continue;
            }
            let ms = |v: u64| v as f64 / 1000.0;
            let _ = writeln!(
                out,
                "{:<18} {:>7} {:>10.2} {:>10.2} {:>10.2} {:>10.2}",
                stage.name(),
                h.len(),
                ms(h.value_at_quantile(0.5)),
                ms(h.value_at_quantile(0.9)),
                ms(h.value_at_quantile(0.99)),
                ms(h.max()),
            );
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_reports() {
        let m = Metrics::new();
        for i in 1..=100 {
            m.record(Stage::Encode, Duration::from_micros(i * 100));
        }
        assert_eq!(m.count(Stage::Encode), 100);
        let p50 = m.percentile(Stage::Encode, 50.0);
        assert!((4900..=5100).contains(&p50), "{p50}");
        let r = m.report();
        assert!(r.contains("encode"));
        assert!(!r.contains("capture"));
    }
}
