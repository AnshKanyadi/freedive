//! Synthetic screens for tests and the engine benchmark.

use crate::engine::{Captured, ScreenSource};
use crate::frame::{Frame, MonitorInfo, Rect};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

pub fn solid_frame(width: u32, height: u32, value: u8) -> Frame {
    Frame {
        seq: 0,
        width,
        height,
        pixels: Arc::new(vec![value; (width * height * 4) as usize]),
        monitor: MonitorInfo {
            x: 0,
            y: 0,
            width,
            height,
            scale: 1.0,
        },
        masks: Arc::new(Vec::new()),
        captured_at: Instant::now(),
    }
}

/// A fake desktop. Mostly static, with a small blinking region (like a cursor
/// or clock) and a larger region that changes whenever `pokes` is bumped,
/// which the benchmark does after every action to mimic a UI reacting.
pub struct SyntheticScreen {
    pub monitor: MonitorInfo,
    width: u32,
    height: u32,
    base: Vec<u8>,
    tick: u64,
    seen_pokes: u64,
    pub pokes: Arc<AtomicU64>,
    pub private: Vec<Rect>,
}

impl SyntheticScreen {
    pub fn new(width: u32, height: u32, scale: f32) -> Self {
        let mut base = vec![0u8; (width * height * 4) as usize];
        // Some texture so JPEG has real work to do.
        for (i, px) in base.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = (i as u32 % width) as u8;
            let y = (i as u32 / width) as u8;
            px.copy_from_slice(&[x, y, x ^ y, 255]);
        }
        Self {
            monitor: MonitorInfo {
                x: 0,
                y: 0,
                width: (width as f32 / scale) as u32,
                height: (height as f32 / scale) as u32,
                scale,
            },
            width,
            height,
            base,
            tick: 0,
            seen_pokes: 0,
            pokes: Arc::new(AtomicU64::new(0)),
            private: Vec::new(),
        }
    }

    fn fill(&mut self, r: Rect, v: u8) {
        let stride = self.width as usize * 4;
        for y in r.y as usize..(r.bottom() as usize).min(self.height as usize) {
            let row = y * stride;
            let x0 = r.x as usize * 4;
            let x1 = (r.right() as usize).min(self.width as usize) * 4;
            self.base[row + x0..row + x1].fill(v);
        }
    }
}

impl ScreenSource for SyntheticScreen {
    fn monitor(&self) -> MonitorInfo {
        self.monitor
    }

    fn grab(&mut self) -> Result<Captured, String> {
        self.tick += 1;
        // Blinking caret every half second at 30 Hz.
        let caret = if (self.tick / 15).is_multiple_of(2) {
            255
        } else {
            0
        };
        self.fill(Rect::new(40, 40, 2, 18), caret);

        let pokes = self.pokes.load(Ordering::Relaxed);
        if pokes != self.seen_pokes {
            self.seen_pokes = pokes;
            let w = self.width / 3;
            let h = self.height / 3;
            let x = ((pokes * 97) % (self.width - w) as u64) as i32;
            self.fill(
                Rect::new(x, (self.height / 3) as i32, w, h),
                (pokes * 31) as u8,
            );
        }

        Ok(Captured {
            width: self.width,
            height: self.height,
            pixels: Arc::new(self.base.clone()),
        })
    }

    fn private_rects(&mut self) -> Vec<Rect> {
        self.private.clone()
    }
}
